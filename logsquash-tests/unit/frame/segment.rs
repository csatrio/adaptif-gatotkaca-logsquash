use super::*;
use crate::dataframe::{DataFrame, DataFrameOptions};
use crate::fs::StdFs;
use crate::schema::Column;
use crate::types::{ColumnType, Value};
use std::sync::Arc;

fn words() -> Arc<Words> {
    Words::new(1 << 20)
}

/// A crafted index whose block count wraps (`rows` x `columns` past `u64`) or whose rows do not fit a `u32` is
/// `Corrupt`: a wrapped product once matched a short block table, and later lookups ran past its end.
#[test]
fn an_index_whose_block_count_wraps_is_corrupt() {
    let block = || BlockRef { offset: 0, comp_len: 0, raw_len: 9, checksum: 0 }; // one row, no nulls
    let column = || ColumnBlock { block: block(), min: 0, max: 0, non_null: 0 };
    let index = |rows: u64| Index { rows, block_rows: 1, columns: 2, column_blocks: vec![column(), column()], heap_blocks: Vec::new() };
    assert!(Index::decode(&index(1).encode()).is_ok());
    let mut bomb = index(1);
    bomb.column_blocks[1].block.raw_len = u32::MAX; // a frame that really expands to 4 GiB would pass zstd
    assert!(matches!(Index::decode(&bomb.encode()), Err(Error::Corrupt("column block size"))));
    for rows in [(1 << 63) + 1, u64::from(u32::MAX) + 1, u64::MAX] {
        assert!(matches!(Index::decode(&index(rows).encode()), Err(Error::Corrupt(_))), "{rows}");
    }
}

/// A row-heap block is the heap from its start to the start of the next block, and the last one is capped: a header
/// that states another size is refused whatever the frame holds (a frame that really expands to 4 GiB would pass zstd).
#[test]
fn a_row_heap_block_of_another_size_than_the_table_says_is_corrupt() {
    let block = |raw_len: u32| BlockRef { offset: 0, comp_len: 0, raw_len, checksum: 0 };
    let index = |heap_blocks: Vec<(u64, BlockRef)>| Index { rows: 0, block_rows: 1, columns: 0, column_blocks: Vec::new(), heap_blocks };
    let refused = |heap_blocks| matches!(Index::decode(&index(heap_blocks).encode()), Err(Error::Corrupt("row heap block size")));
    assert!(Index::decode(&index(vec![(0, block(10)), (10, block(7))]).encode()).is_ok());
    assert!(Index::decode(&index(Vec::new()).encode()).is_ok());
    assert!(refused(vec![(0, block(11)), (10, block(7))]), "the first block is longer than the heap up to the next");
    assert!(refused(vec![(0, block(9)), (10, block(7))]), "and shorter");
    assert!(refused(vec![(5, block(10))]), "the heap starts at 0");
    assert!(refused(vec![(10, block(10)), (0, block(10))]), "starts do not go back");
    assert!(refused(vec![(0, block(u32::MAX))]), "the last block states 4 GiB");
    let cap = crate::codec::MAX_BLOCK_RAW_BYTES as u32;
    assert!(Index::decode(&index(vec![(0, block(cap))]).encode()).is_ok());
    assert!(refused(vec![(0, block(cap + 1))]));
}

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("id", ColumnType::I64),
        Column::new("score", ColumnType::F64),
        Column::new("msg", ColumnType::String),
        Column::new("raw", ColumnType::Blob),
        Column::new("flag", ColumnType::Bool),
    ])
    .unwrap()
}

fn filled(shared: &Arc<Words>, rows: i64) -> DataFrame {
    let options = DataFrameOptions { row_heap_block_bytes: 200, ..DataFrameOptions::default() };
    let frame = DataFrame::with_options(schema(), shared.clone(), options);
    for i in 0..rows {
        let msg = format!("message number {} says hello to {}", i % 7, i);
        let null = i % 5 == 0;
        let blob = [i as u8; 3];
        let row = [
            Value::I64(i - 50),
            if null { Value::Null } else { Value::F64(i as f64 / 4.0) },
            if i % 11 == 0 { Value::Null } else { Value::Str(&msg) },
            Value::Blob(&blob),
            Value::Bool(i % 2 == 0),
        ];
        frame.push_row(&row).unwrap();
    }
    frame
}

fn pool() -> Arc<FilePool<StdFs>> {
    FilePool::new(DEFAULT_MAX_OPEN_SEGMENTS)
}

fn write(frame: &DataFrame, dir: &Path, block_rows: usize) -> std::path::PathBuf {
    let path = dir.join("a.seg");
    let bytes = frame.with_inner(|inner| encode_segment(inner, WriteOptions { block_rows, zstd_level: 3 })).unwrap();
    crate::fs::FsExt::write_new_file(&StdFs, &path, bytes).unwrap();
    path
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn round_trips_across_many_blocks() {
    let shared = words();
    let frame = filled(&shared, 1000);
    let dir = tempfile::tempdir().unwrap();
    let path = write(&frame, dir.path(), 64);
    let reader = SegmentReader::open(&StdFs, &path, 5, &pool()).unwrap();
    assert_eq!(reader.rows(), 1000);
    let store = &shared;
    for row in (0..1000).chain([999, 0, 500]) {
        assert_eq!(reader.row(frame.schema(), store, row).unwrap(), frame.row(row).unwrap(), "row {row}");
    }
    let mut out = bytes::BytesMut::new();
    assert!(reader.write_string(store, 1, 2, &mut out).unwrap());
    assert_eq!(&out[..], b"message number 1 says hello to 1");
    assert!(!reader.write_string(store, 0, 2, &mut out).unwrap());
    assert!(matches!(reader.value(frame.schema(), store, 1000, 0), Err(Error::RowOutOfRange)));
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn min_max_and_null_counts_are_recorded_per_block() {
    let shared = words();
    let frame = filled(&shared, 100);
    let dir = tempfile::tempdir().unwrap();
    let reader = SegmentReader::open(&StdFs, &write(&frame, dir.path(), 40), 5, &pool()).unwrap();
    let (min, max, non_null) = reader.column_block_stats(1, 0); // ids 40..79 are -10..29
    assert_eq!((min, max, non_null), (crate::cell::from_signed(-10), crate::cell::from_signed(29), 40));
    let (_, _, score_non_null) = reader.column_block_stats(0, 1); // rows 0, 5, 10, ... are null
    assert_eq!(score_non_null, 32);
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn empty_and_all_null_segments() {
    let shared = words();
    let dir = tempfile::tempdir().unwrap();
    let empty = DataFrame::new(schema(), shared.clone());
    let reader = SegmentReader::open(&StdFs, &write(&empty, dir.path(), 64), 5, &pool()).unwrap();
    assert_eq!(reader.rows(), 0);
    let nulls = DataFrame::new(schema(), shared.clone());
    nulls.push_row(&[Value::Null, Value::Null, Value::Null, Value::Null, Value::Null]).unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    let reader = SegmentReader::open(&StdFs, &write(&nulls, dir2.path(), 64), 5, &pool()).unwrap();
    let store = &shared;
    assert_eq!(reader.row(nulls.schema(), store, 0).unwrap(), vec![OwnedValue::Null; 5]);
    assert_eq!(reader.column_block_stats(0, 2), (0, 0, 0));
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn corruption_is_detected() {
    let shared = words();
    let frame = filled(&shared, 300);
    let dir = tempfile::tempdir().unwrap();
    let path = write(&frame, dir.path(), 64);
    let good = std::fs::read(&path).unwrap();
    let store = &shared;

    // a flipped byte inside a data block is caught by that block's checksum when it is read
    let mut bad = good.clone();
    bad[100] ^= 0xff;
    std::fs::write(&path, &bad).unwrap();
    let reader = SegmentReader::open(&StdFs, &path, 5, &pool()).unwrap();
    let all_ok = (0..300).all(|row| reader.row(frame.schema(), store, row).is_ok());
    assert!(!all_ok);

    // damage to the index, the footer or the length is caught when opening
    for position in [good.len() - 1, good.len() - 20, good.len() - 40] {
        let mut bad = good.clone();
        bad[position] ^= 0x55;
        std::fs::write(&path, &bad).unwrap();
        assert!(SegmentReader::open(&StdFs, &path, 5, &pool()).is_err(), "byte {position}");
    }
    std::fs::write(&path, &good[..good.len() - 5]).unwrap();
    assert!(SegmentReader::open(&StdFs, &path, 5, &pool()).is_err());
    std::fs::write(&path, &good).unwrap();
    assert!(SegmentReader::open(&StdFs, &path, 4, &pool()).is_err()); // wrong column count
    assert!(SegmentReader::open(&StdFs, &path, 5, &pool()).is_ok());
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn readers_reopen_files_closed_by_the_pool() {
    let shared = words();
    let frame = filled(&shared, 300);
    let dirs: Vec<_> = (0..5).map(|_| tempfile::tempdir().unwrap()).collect();
    let pool = FilePool::<StdFs>::new(2);
    let readers: Vec<_> = dirs.iter().map(|d| SegmentReader::open(&StdFs, &write(&frame, d.path(), 32), 5, &pool).unwrap()).collect();
    assert_eq!(pool.open_files(), 2);
    let store = &shared;
    for round in 0..3 {
        for (i, reader) in readers.iter().enumerate() {
            // a fresh reader of the same file has an empty cache, so every block read goes to the file
            let fresh = SegmentReader::open(&StdFs, &dirs[i].path().join("a.seg"), 5, &pool).unwrap().with_own_cache(0);
            for row in (round..300).step_by(37) {
                assert_eq!(reader.row(frame.schema(), store, row).unwrap(), frame.row(row).unwrap());
                assert_eq!(fresh.row(frame.schema(), store, row).unwrap(), frame.row(row).unwrap());
                assert!(pool.open_files() <= 2);
            }
        }
    }
    drop(readers);
    assert!(pool.open_files() <= 2);
    pool.set_limit(1);
    assert!(pool.open_files() <= 1);
    let reader = SegmentReader::open(&StdFs, &dirs[0].path().join("a.seg"), 5, &pool).unwrap();
    drop(reader);
    assert_eq!(pool.open_files(), 0, "a dropped reader closes its file");
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn a_missing_or_replaced_file_fails_after_eviction() {
    let shared = words();
    let frame = filled(&shared, 300);
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let pool = FilePool::<StdFs>::new(1);
    let first = SegmentReader::open(&StdFs, &write(&frame, a.path(), 32), 5, &pool).unwrap().with_own_cache(0);
    let second = SegmentReader::open(&StdFs, &write(&frame, b.path(), 32), 5, &pool).unwrap().with_own_cache(0);
    let store = &shared;
    assert!(first.row(frame.schema(), store, 1).is_ok());
    assert!(second.row(frame.schema(), store, 1).is_ok()); // closes the file of `first`

    std::fs::remove_file(a.path().join("a.seg")).unwrap();
    let err = first.row(frame.schema(), store, 2).unwrap_err();
    assert!(matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{err:?}");
    assert!(second.row(frame.schema(), store, 2).is_ok());

    // a different file under the same name is not read in place of the old one
    let other = filled(&shared, 299);
    write(&other, a.path(), 32);
    assert!(matches!(first.row(frame.schema(), store, 2), Err(Error::Io(_))));
    assert!(second.row(frame.schema(), store, 3).is_ok());
}

// -----------------------------------------------------------------------------------------------------------------
// The block cache and the file pool under several threads. One race per test, sized for Miri (`just miri` tries
// several schedules of each) and run in full natively. Miri runs neither real files nor zstd, so these use a file
// system in memory and, where Miri runs them, readers put together by hand whose blocks are kept as decoded.

const fn sized(native: usize, miri: usize) -> usize {
    if cfg!(miri) { miri } else { native }
}

/// The files of a [`MemFs`] by path: the identity and the bytes of each.
type MemFiles = std::collections::HashMap<PathBuf, (u64, Arc<Vec<u8>>)>;

/// Files in memory. A file put again under the same path is another file (another identity).
#[derive(Clone, Default)]
struct MemFs {
    files: Arc<std::sync::Mutex<MemFiles>>,
    opened: Arc<AtomicUsize>,
}

struct MemFile {
    id: u64,
    bytes: Arc<Vec<u8>>,
}

impl MemFs {
    fn put(&self, path: &Path, bytes: Vec<u8>) {
        let mut files = self.files.lock().unwrap();
        let id = files.len() as u64 + 1;
        files.insert(path.to_path_buf(), (id, Arc::new(bytes)));
    }
}

fn unsupported<T>() -> std::io::Result<T> {
    Err(std::io::ErrorKind::Unsupported.into())
}

impl FileHandle for MemFile {
    fn read_exact_at(&self, mut buf: Vec<u8>, offset: u64) -> std::io::Result<Vec<u8>> {
        let end = offset as usize + buf.len();
        buf.copy_from_slice(self.bytes.get(offset as usize..end).ok_or(std::io::ErrorKind::UnexpectedEof)?);
        Ok(buf)
    }

    fn write_all_at(&self, _: Vec<u8>, _: u64) -> std::io::Result<Vec<u8>> {
        unsupported()
    }

    fn stat(&self) -> std::io::Result<FileStat> {
        Ok(FileStat { len: self.bytes.len() as u64, id: (0, self.id) })
    }

    fn set_len(&self, _: u64) -> std::io::Result<()> {
        unsupported()
    }

    fn sync_all(&self) -> std::io::Result<()> {
        Ok(())
    }
}

impl FsBase for MemFs {
    type File = MemFile;
}

impl FileSystem for MemFs {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<MemFile> {
        assert_eq!(mode, OpenMode::Read, "a segment reader only reads");
        let (id, bytes) = self.files.lock().unwrap().get(path).cloned().ok_or(std::io::ErrorKind::NotFound)?;
        self.opened.fetch_add(1, Ordering::Relaxed);
        Ok(MemFile { id, bytes })
    }

    fn read(&self, _: &Path) -> std::io::Result<Vec<u8>> {
        unsupported()
    }

    fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        unsupported()
    }

    fn remove_file(&self, _: &Path) -> std::io::Result<()> {
        unsupported()
    }

    fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
        unsupported()
    }

    fn read_dir(&self, _: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
        unsupported()
    }

    fn stat(&self, _: &Path) -> std::io::Result<Option<FileStat>> {
        unsupported()
    }

    fn sync_dir(&self, _: &Path) -> std::io::Result<()> {
        unsupported()
    }
}

/// Rows of a block of a reader made by [`bare_reader`].
const BARE_ROWS: usize = 8;

/// A reader of `blocks` column blocks (one column) and as many row-heap blocks, made without a segment file to
/// decode: its file holds 64 times the byte `tag`, and its blocks are given to it with [`keep_block`].
fn bare_reader(fs: &MemFs, pool: &Arc<FilePool<MemFs>>, tag: u8, blocks: usize) -> SegmentReader<MemFs> {
    let path = PathBuf::from(format!("{tag}.seg"));
    fs.put(&path, vec![tag; 64]);
    let file = fs.open(&path, OpenMode::Read).unwrap();
    let file_id = FileHandle::stat(&file).unwrap();
    let block = BlockRef { offset: 0, comp_len: 0, raw_len: 0, checksum: 0 };
    let index = Index {
        rows: (blocks * BARE_ROWS) as u64,
        block_rows: BARE_ROWS as u32,
        columns: 1,
        column_blocks: vec![ColumnBlock { block, min: 0, max: u64::MAX, non_null: BARE_ROWS as u32 }; blocks],
        heap_blocks: (0..blocks).map(|i| (i as u64 * 100, block)).collect(),
    };
    let slot = pool.register();
    pool.insert(&slot, file);
    SegmentReader::new(fs, path, file_id, (slot, Arc::clone(pool)), None, (0, 64), index)
}

/// The cell of every row of column block `at` of a bare reader.
fn bare_cell(at: usize) -> u64 {
    0x0102_0304_0506_0708 * (at as u64 + 1)
}

/// What a read of column block `at` does after the file gave its bytes: decodes them and keeps the block.
fn keep_block(reader: &SegmentReader<MemFs>, at: usize) -> Arc<ColumnData> {
    let mut raw = vec![0u8];
    (0..8).for_each(|plane| raw.extend(std::iter::repeat_n((bare_cell(at) >> (8 * plane)) as u8, BARE_ROWS)));
    reader.keep_column(at, &raw).unwrap()
}

fn assert_block(data: &ColumnData, at: usize) {
    assert_eq!(data.cells, [bare_cell(at); BARE_ROWS], "column block {at}");
}

/// Files that slots of the pool hold now.
fn pooled_files(pool: &FilePool<MemFs>) -> usize {
    pool.readers.load().iter().filter_map(Weak::upgrade).filter(|slot| slot.file.is_some()).count()
}

#[test]
fn a_memo_fetches_a_block_once_and_keeps_it_after_a_failed_fetch() {
    let memo = BlockMemo::new(2);
    let fetched = Cell::new(0);
    let block = |fill: u64| {
        fetched.set(fetched.get() + 1);
        Ok(Arc::new(ColumnData { cells: vec![fill; 4], nulls: None }))
    };
    assert_eq!(memo.column(0, 0, || block(7), |data| data.cells[1]).unwrap(), 7);
    assert_eq!(memo.column(0, 0, || block(8), |data| data.cells[1]).unwrap(), 7, "the kept block, not a new one");
    assert_eq!(fetched.get(), 1);
    // another column has its own place; another block of the same column replaces the kept one
    assert_eq!(memo.column(1, 1, || block(9), |data| data.cells[0]).unwrap(), 9);
    assert_eq!(memo.column(0, 0, || block(8), |data| data.cells[0]).unwrap(), 7);
    assert_eq!(fetched.get(), 2);
    // a fetch that fails loses nothing
    let failed = memo.column(0, 2, || Err(Error::Corrupt("gone")), |data: &ColumnData| data.cells[0]);
    assert!(matches!(failed, Err(Error::Corrupt("gone"))));
    assert_eq!(memo.column(0, 0, || block(8), |data| data.cells[0]).unwrap(), 7);
    assert_eq!(fetched.get(), 2);
    assert_eq!(memo.column(0, 2, || block(5), |data| data.cells[0]).unwrap(), 5);
    assert_eq!(memo.column(0, 0, || block(6), |data| data.cells[0]).unwrap(), 6, "block 0 was replaced by block 2");
    // a call from inside a call finds the place empty and fetches: no panic, the right block
    let nested = memo.column(1, 1, || block(1), |outer| outer.cells[0] + memo.column(1, 1, || block(3), |inner| inner.cells[0]).unwrap());
    assert_eq!(nested.unwrap(), 9 + 3);
    // the row heap: one place, and its number can be asked for
    let first = memo.heap(|kept| Ok(kept.unwrap_or(4)), |_| Ok(Arc::new(vec![1, 2, 3])), |index, bytes| (index, bytes.len()));
    assert_eq!(first.unwrap(), (4, 3));
    let again = memo.heap(|kept| Ok(kept.unwrap_or(0)), |_| Ok(Arc::new(vec![1])), |index, bytes| (index, bytes.len()));
    assert_eq!(again.unwrap(), (4, 3), "the kept block was offered and used");
    let refused = memo.heap(|_| Err(Error::Corrupt("nowhere")), |_| Ok(Arc::new(vec![1])), |_, bytes| bytes.len());
    assert!(matches!(refused, Err(Error::Corrupt("nowhere"))));
    let other = memo.heap(|_| Ok(5), |_| Err(Error::Corrupt("gone")), |_, bytes: &[u8]| bytes.len());
    assert!(matches!(other, Err(Error::Corrupt("gone"))));
    let kept = memo.heap(|kept| Ok(kept.unwrap_or(0)), |_| Ok(Arc::new(vec![1])), |index, bytes| (index, bytes.len()));
    assert_eq!(kept.unwrap(), (4, 3), "neither failure lost the kept block");
    // the read of one row has no memo
    assert!(BlockMemo::for_read(Prefetch::Block, 2).is_none() && BlockMemo::for_read(Prefetch::Column, 2).is_some());
}

#[test]
fn cells_read_through_a_memo_are_those_of_the_blocks() {
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    let reader = bare_reader(&fs, &pool, 1, 3);
    (0..3).for_each(|at| _ = keep_block(&reader, at));
    let rows = BARE_ROWS as u64;
    let order = [0, 1, rows, 0, 2 * rows + 1, rows + 1, 3 * rows - 1, 0];
    let read = reader
        .with_blocks(Prefetch::Block, |blocks| order.iter().map(|&row| SegmentRows::cell(blocks, row, 0)).collect::<Result<Vec<_>>>());
    let expected: Vec<(u64, bool)> = order.iter().map(|&row| (bare_cell((row / rows) as usize), false)).collect();
    assert_eq!(read.unwrap(), expected);
    // the memo holds a block for its read only: with the cache emptied, the next read finds nothing
    reader.cells.columns.iter().for_each(|cell| drop(cell.take()));
    let missing = reader.with_blocks(Prefetch::Block, |blocks| SegmentRows::cell(blocks, 0, 0));
    assert!(missing.is_err(), "a bare reader has no file to read the block from");
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn a_memo_gives_the_rows_the_reader_gives() {
    let shared = words();
    let frame = filled(&shared, 600);
    let dir = tempfile::tempdir().unwrap();
    let path = write(&frame, dir.path(), 64);
    // with no cache at all, so that every block a read has comes from its memo or the file
    for (limit, prefetch) in [(DEFAULT_CACHE_BYTES, Prefetch::Block), (0, Prefetch::Column), (0, Prefetch::Block)] {
        let reader = SegmentReader::open(&StdFs, &path, 5, &pool()).unwrap().with_own_cache(limit);
        let orders: [Vec<u64>; 3] = [(0..600).collect(), (0..600).rev().collect(), (0..300).flat_map(|i| [i, 599 - i]).collect()];
        for order in &orders {
            let rows = reader.with_blocks(prefetch, |blocks| {
                order.iter().map(|&row| blocks.row(frame.schema(), &shared, row)).collect::<Result<Vec<_>>>()
            });
            let expected: Vec<_> = order.iter().map(|&row| frame.row(row).unwrap()).collect();
            assert_eq!(rows.unwrap(), expected);
            let texts = reader.with_blocks(prefetch, |blocks| {
                let mut texts = Vec::new();
                for &row in order {
                    let mut out = Vec::new();
                    texts.push(blocks.write_string(&shared, row, 2, &mut out)?.then_some(out));
                }
                Ok(texts)
            });
            let expected: Vec<_> = order.iter().map(|&row| reader.value(frame.schema(), &shared, row, 2).unwrap()).collect();
            for (text, value) in texts.unwrap().into_iter().zip(expected) {
                match value {
                    OwnedValue::Str(s) => assert_eq!(text.as_deref(), Some(s.as_bytes())),
                    other => assert_eq!((text, other), (None, OwnedValue::Null)),
                }
            }
            let range = reader.with_blocks(Prefetch::Column, |blocks| RowSource::range(blocks, 0, 0, 100));
            assert_eq!(range.unwrap(), SegmentRows::range(&reader, 0, 0, 100).unwrap());
        }
    }
}

/// The bytes counted for one column block of a bare reader.
const BARE_BLOCK: usize = 8 * BARE_ROWS;

fn kept_columns(reader: &SegmentReader<MemFs>) -> usize {
    reader.cells.columns.iter().filter(|cell| cell.is_some()).count()
}

#[test]
fn a_kind_that_is_off_is_never_kept() {
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    let no_columns = StoreCache::new(DEFAULT_CACHE_BYTES, None, false, true);
    let reader = bare_reader(&fs, &pool, 1, 3).with_cache(&no_columns);
    assert_block(&keep_block(&reader, 1), 1);
    assert_eq!(reader.keep_heap(1, vec![7; 10]).len(), 10);
    assert_eq!((kept_columns(&reader), reader.cells.heap[1].is_some(), no_columns.bytes()), (0, true, 10));

    let no_heap = StoreCache::new(DEFAULT_CACHE_BYTES, None, true, false);
    let reader = bare_reader(&fs, &pool, 2, 3).with_cache(&no_heap);
    assert_block(&keep_block(&reader, 1), 1);
    assert_eq!(reader.keep_heap(1, vec![7; 10]).len(), 10);
    assert_eq!((kept_columns(&reader), reader.cells.heap[1].is_some(), no_heap.bytes()), (1, false, BARE_BLOCK));
}

#[test]
fn the_store_limit_empties_the_segment_filled_longest_ago() {
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    // room for two segments of two blocks in the store, and more than that per segment
    let cache = StoreCache::new(DEFAULT_CACHE_BYTES, Some(4 * BARE_BLOCK), true, true);
    let readers: Vec<_> = (1..=3).map(|tag| bare_reader(&fs, &pool, tag, 2).with_cache(&cache)).collect();
    for reader in &readers[..2] {
        (0..2).for_each(|at| _ = keep_block(reader, at));
    }
    assert_eq!((kept_columns(&readers[0]), kept_columns(&readers[1]), cache.bytes()), (2, 2, 4 * BARE_BLOCK));
    // the third segment: the first one, filled longest ago, goes whole
    keep_block(&readers[2], 0);
    assert_eq!((kept_columns(&readers[0]), kept_columns(&readers[1]), kept_columns(&readers[2])), (0, 2, 1));
    assert_eq!(cache.bytes(), 3 * BARE_BLOCK);
    // the first one is filled again: it is the newest now, and the second goes when room is needed
    (0..2).for_each(|at| _ = keep_block(&readers[0], at));
    assert_eq!((kept_columns(&readers[0]), kept_columns(&readers[1]), kept_columns(&readers[2])), (2, 0, 1));
    assert_eq!(cache.bytes(), 3 * BARE_BLOCK);
    // a reader that is dropped gives its bytes back
    drop(readers);
    assert_eq!(cache.bytes(), 0);
}

#[test]
fn one_segment_holds_no_more_than_the_store_limit() {
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    let cache = StoreCache::new(DEFAULT_CACHE_BYTES, Some(2 * BARE_BLOCK), true, true);
    let reader = bare_reader(&fs, &pool, 1, 5).with_cache(&cache);
    for at in 0..5 {
        keep_block(&reader, at);
        assert!(cache.bytes() <= 2 * BARE_BLOCK && kept_columns(&reader) <= 2, "after block {at}");
    }
    // an index loaded on demand is counted with the blocks and goes with them; one larger than the limit is not kept
    let index = |bytes: usize| {
        let mut file = b"LSQIDX01".to_vec();
        file.extend_from_slice(&0u32.to_le_bytes());
        file.resize(file.len() + bytes, 0);
        Arc::new(SegmentIndex::from_vec(file).unwrap())
    };
    let small = index(BARE_BLOCK);
    reader.keep_index(&small);
    assert!(reader.kept_index().is_some_and(|kept| Arc::ptr_eq(&kept, &small)) && cache.bytes() <= 2 * BARE_BLOCK + 12);
    reader.keep_index(&index(3 * BARE_BLOCK));
    assert!(reader.kept_index().is_some_and(|kept| Arc::ptr_eq(&kept, &small)), "too large to keep: the kept one stays");
    (0..3).for_each(|at| _ = keep_block(&reader, at));
    assert!(reader.kept_index().is_none(), "emptied with the blocks of its segment");
}

/// An index of `bytes` bytes beside its header (12 bytes more are counted).
fn bare_index(bytes: usize) -> Arc<SegmentIndex> {
    let mut file = b"LSQIDX01".to_vec();
    file.extend_from_slice(&0u32.to_le_bytes());
    file.resize(file.len() + bytes, 0);
    Arc::new(SegmentIndex::from_vec(file).unwrap())
}

#[test]
fn an_index_loaded_on_demand_stays_when_the_blocks_of_its_segment_are_emptied() {
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    // a segment keeps four blocks, or the index and two
    let cache = StoreCache::new(4 * BARE_BLOCK, None, true, true);
    let reader = bare_reader(&fs, &pool, 1, 6).with_cache(&cache);
    let index = bare_index(2 * BARE_BLOCK - 12);
    reader.keep_index(&index);
    for at in 0..6 {
        keep_block(&reader, at);
        assert!(reader.kept_index().is_some_and(|kept| Arc::ptr_eq(&kept, &index)), "the index went with the blocks at block {at}");
        assert!(cache.bytes() <= 4 * BARE_BLOCK && kept_columns(&reader) <= 2, "after block {at}");
    }
    // the same index kept again (two queries loaded it at once) is counted once
    reader.keep_index(&index);
    assert_eq!(cache.bytes(), 2 * BARE_BLOCK + kept_columns(&reader) * BARE_BLOCK);
    drop(reader);
    assert_eq!(cache.bytes(), 0);
}

#[test]
fn a_budget_bounds_the_stores_that_share_it_and_empties_the_segment_read_longest_ago() {
    let (fs, pool) = (MemFs::default(), FilePool::new(8));
    // room for two segments of two blocks in the budget; no limit of their own in the two stores
    let budget = CacheBudget::new(4 * BARE_BLOCK);
    let caches = [0, 1].map(|_| StoreCache::with_budget(DEFAULT_CACHE_BYTES, None, Some(&budget), true, true));
    let readers: Vec<_> = (0..4u8).map(|tag| bare_reader(&fs, &pool, tag, 2).with_cache(&caches[usize::from(tag) % 2])).collect();
    let kept = |readers: &[SegmentReader<MemFs>]| readers.iter().map(kept_columns).collect::<Vec<_>>();
    let fill = |reader: &SegmentReader<MemFs>| (0..2).for_each(|at| _ = keep_block(reader, at));
    // a segment of each store: the budget is full
    fill(&readers[0]);
    fill(&readers[1]);
    assert_eq!((kept(&readers), budget.cached_bytes()), (vec![2, 2, 0, 0], 4 * BARE_BLOCK));
    assert_eq!((caches[0].bytes(), caches[1].bytes()), (2 * BARE_BLOCK, 2 * BARE_BLOCK));
    // the first segment is read again (everything is kept: nothing is stored), then a third is filled: the second
    // goes, which was read longest ago, though it was filled last and is of the other store
    readers[0].with_blocks(Prefetch::Block, |rows| SegmentRows::cell(rows, 0, 0)).unwrap();
    fill(&readers[2]);
    assert_eq!((kept(&readers), budget.cached_bytes()), (vec![2, 0, 2, 0], 4 * BARE_BLOCK));
    // the store of the segment that went has its bytes back too
    assert_eq!((caches[0].bytes(), caches[1].bytes()), (4 * BARE_BLOCK, 0));
    // without the read, the order is that of the filling
    fill(&readers[3]);
    assert_eq!((kept(&readers), budget.cached_bytes()), (vec![0, 0, 2, 2], 4 * BARE_BLOCK));
    // a store that is closed gives the budget its bytes back
    let mut readers = readers;
    readers.retain(|reader| !Arc::ptr_eq(&reader.cache, &caches[0]));
    assert_eq!((budget.cached_bytes(), caches[0].bytes(), caches[1].bytes()), (2 * BARE_BLOCK, 0, 2 * BARE_BLOCK));
    drop(readers);
    assert_eq!(budget.cached_bytes(), 0);
    assert_eq!(format!("{budget:?}"), format!("CacheBudget {{ limit_bytes: {}, cached_bytes: 0 }}", 4 * BARE_BLOCK));
}

#[test]
fn a_store_obeys_its_own_limit_inside_a_budget_and_a_segment_the_budget() {
    let (fs, pool) = (MemFs::default(), FilePool::new(8));
    let budget = CacheBudget::new(3 * BARE_BLOCK);
    // the first store may keep one block, the second has no limit of its own: the budget is its limit per segment
    let small = StoreCache::with_budget(DEFAULT_CACHE_BYTES, Some(BARE_BLOCK), Some(&budget), true, true);
    let large = StoreCache::with_budget(DEFAULT_CACHE_BYTES, None, Some(&budget), true, true);
    let (a, b) = (bare_reader(&fs, &pool, 1, 4).with_cache(&small), bare_reader(&fs, &pool, 2, 8).with_cache(&large));
    for at in 0..4 {
        keep_block(&a, at);
        assert!(small.bytes() <= BARE_BLOCK, "after block {at}");
    }
    for at in 0..8 {
        keep_block(&b, at);
        assert!(large.bytes() <= 3 * BARE_BLOCK && budget.cached_bytes() <= 3 * BARE_BLOCK, "after block {at}");
    }
    assert_eq!(budget.cached_bytes(), small.bytes() + large.bytes());
}

#[test]
fn readers_of_two_stores_fill_one_budget_while_segments_are_emptied() {
    let (fs, pool) = (MemFs::default(), FilePool::new(8));
    // less than the four segments hold together, so the threads empty each other's segments all the time
    let budget = CacheBudget::new(6 * BARE_BLOCK);
    let caches = [0, 1].map(|_| StoreCache::with_budget(3 * BARE_BLOCK, Some(5 * BARE_BLOCK), Some(&budget), true, true));
    let readers: Vec<_> = (0..4u8).map(|tag| bare_reader(&fs, &pool, tag, 4).with_cache(&caches[usize::from(tag) % 2])).collect();
    let (threads, rounds) = if cfg!(miri) { (2, 12) } else { (4, 20_000) };
    std::thread::scope(|scope| {
        for thread in 0..threads {
            let readers = &readers;
            scope.spawn(move || {
                for round in 0..rounds {
                    let reader = &readers[(thread + round) % 4];
                    // a read of the segment, which notes its use, then a block of it
                    reader.cells.touch();
                    assert_block(&keep_block(reader, round % 4), round % 4);
                }
            });
        }
        let readers = &readers;
        scope.spawn(move || (0..rounds).for_each(|round| readers[round % 4].cells.empty()));
    });
    // every byte added to a sum was added to one segment, and taken out with it: in the stores and in the budget
    let counted = |tags: [usize; 2]| tags.iter().map(|&tag| readers[tag].cells.kept()).sum::<usize>();
    assert_eq!((caches[0].bytes(), caches[1].bytes()), (counted([0, 2]), counted([1, 3])));
    assert_eq!(budget.cached_bytes(), caches[0].bytes() + caches[1].bytes());
    drop(readers);
    assert_eq!((budget.cached_bytes(), caches[0].bytes(), caches[1].bytes()), (0, 0, 0));
}

#[test]
fn the_sum_of_the_cache_is_the_sum_of_its_segments() {
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    let cache = StoreCache::new(3 * BARE_BLOCK, Some(4 * BARE_BLOCK), true, true);
    let readers: Vec<_> = (1..=2).map(|tag| bare_reader(&fs, &pool, tag, 4).with_cache(&cache)).collect();
    let rounds = if cfg!(miri) { 20 } else { 5_000 };
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let readers = &readers;
            scope.spawn(move || {
                for round in 0..rounds {
                    assert_block(&keep_block(&readers[(thread + round) % 2], round % 4), round % 4);
                }
            });
        }
        // and one that empties under them
        let (cache, readers) = (&cache, &readers);
        scope.spawn(move || (0..rounds).for_each(|round| cache.empty(&readers[round % 2].cells)));
    });
    let counted: usize = readers.iter().map(|reader| reader.cells.bytes.load(Ordering::Relaxed)).sum();
    assert_eq!(cache.bytes(), counted, "every byte added to the sum was added to one segment, and taken out with it");
    assert!(counted <= 4 * 4 * BARE_BLOCK * 2, "the counts did not wrap below zero: {counted}");
    drop(readers);
    assert_eq!(cache.bytes(), 0);
}

/// A segment of a pack file reads only inside its part: a block that its index puts past its end (where the next
/// segment lies) is refused before anything is read.
#[test]
fn a_block_outside_its_part_is_corrupt() {
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    let path = PathBuf::from("segments.bin");
    fs.put(&path, vec![9; 300]);
    let id = FileHandle::stat(&fs.open(&path, OpenMode::Read).unwrap()).unwrap().id;
    let pack = PackFile::new(path.clone(), id, &pool);
    // two segments of 100 bytes, at 8 and at 108
    let (base, len) = (8, 100);
    let inside = len - FOOTER_LEN;
    let reader = |offset: u64, comp_len: u32| {
        let block = BlockRef { offset, comp_len, raw_len: 0, checksum: 0 };
        let index = Index {
            rows: BARE_ROWS as u64,
            block_rows: BARE_ROWS as u32,
            columns: 1,
            column_blocks: vec![ColumnBlock { block, min: 0, max: u64::MAX, non_null: BARE_ROWS as u32 }],
            heap_blocks: vec![(0, block)],
        };
        let place = (Arc::clone(&pack.slot), Arc::clone(&pack.pool));
        SegmentReader::new(&fs, path.clone(), FileStat { len: 0, id }, place, Some(Arc::clone(&pack)), (base, len), index)
    };
    let outside = |result: Result<Vec<u8>>| matches!(result, Err(Error::Corrupt("block is outside its segment")));
    let block = |reader: &SegmentReader<MemFs>| reader.index.column_blocks[0].block;
    for (offset, comp_len) in [(inside, 1), (inside - 3, 4), (len, 10), (150, 10), (u64::MAX, 2), (0, u32::MAX)] {
        let reader = reader(offset, comp_len);
        assert!(outside(reader.read_block(&block(&reader))), "{offset}+{comp_len}");
        assert!(reader.verify().is_err() && SegmentRows::cell(&reader, 0, 0).is_err());
    }
    // a block that ends where the footer starts is read, at the offset of the segment in the file; its bytes are
    // not a block (no checksum matches), which is another error
    let reader = reader(inside - 4, 4);
    assert!(matches!(reader.read_block(&block(&reader)), Err(Error::Corrupt("block checksum"))));
    assert_eq!(pool.open_files(), 1, "the readers of a pack share its one open file");
    drop(reader);
    assert_eq!(pool.open_files(), 1, "a reader does not close the file of its pack");
    drop(pack);
    assert_eq!(pool.open_files(), 0);
    // the pack file was replaced by a shorter one while the pool had it closed: refused when it is opened again
    let pack = PackFile::new(path.clone(), id, &pool);
    fs.put(&path, vec![9; 50]);
    assert!(matches!(pack.handle(&fs, 108), Err(Error::Io(_))));
}

#[test]
fn two_threads_keep_the_same_block() {
    // both decode it; both results are equal and either may stay in the cell
    for _ in 0..sized(500, 8) {
        let (fs, pool) = (MemFs::default(), FilePool::new(4));
        let reader = bare_reader(&fs, &pool, 1, 2);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    assert_block(&keep_block(&reader, 1), 1);
                    assert_block(&reader.cells.columns[1].load().expect("nobody empties the cache here"), 1);
                });
            }
        });
        assert_block(&reader.cells.columns[1].load().unwrap(), 1);
        assert!(reader.cells.columns[0].load().is_none());
        assert_eq!(reader.cells.bytes.load(Ordering::Relaxed), 2 * 8 * BARE_ROWS, "both were counted");
    }
}

#[test]
fn the_cache_is_emptied_while_blocks_are_kept_and_read() {
    // a limit of two blocks and four blocks in turn: every third insert empties every cell, under the readers
    const BLOCKS: usize = 4;
    let (fs, pool) = (MemFs::default(), FilePool::new(4));
    let reader = bare_reader(&fs, &pool, 1, BLOCKS).with_own_cache(2 * 8 * BARE_ROWS);
    let rounds = sized(20_000, 30);
    std::thread::scope(|scope| {
        for thread in 0..2 {
            let reader = &reader;
            scope.spawn(move || {
                for round in 0..rounds {
                    let at = (round + thread) % BLOCKS;
                    // what a read does: the cell, or the file and then the cell
                    let data = reader.cells.columns[at].load().unwrap_or_else(|| keep_block(reader, at));
                    assert_block(&data, at);
                    let heap = reader.keep_heap(at, vec![at as u8; 16]);
                    assert_eq!(**heap, [at as u8; 16]);
                }
            });
        }
        scope.spawn(|| {
            for round in 0..rounds {
                for at in 0..BLOCKS {
                    // a block that is there is the right one, and it stays whole after the cell is emptied
                    let (column, heap) = (reader.cells.columns[at].load(), reader.cells.heap[at].load());
                    column.iter().for_each(|data| assert_block(data, at));
                    heap.iter().for_each(|heap| assert_eq!(***heap, [at as u8; 16], "round {round}"));
                }
            }
        });
    });
}

#[test]
fn a_file_is_closed_under_a_read_that_holds_its_handle() {
    // one file may be open and two readers read: each opening closes the other's file
    let (fs, pool) = (MemFs::default(), FilePool::new(1));
    let readers = [bare_reader(&fs, &pool, 1, 1), bare_reader(&fs, &pool, 2, 1)];
    assert_eq!((pool.open_files(), pooled_files(&pool)), (1, 1));
    let rounds = sized(20_000, 25);
    std::thread::scope(|scope| {
        for (reader, tag) in readers.iter().zip([1u8, 2]) {
            scope.spawn(move || {
                for _ in 0..rounds {
                    let handle = reader.handle().unwrap();
                    std::thread::yield_now();
                    // the handle keeps the file open for this read, whatever the pool did meanwhile
                    assert_eq!(handle.file.read_exact_at(vec![0; 4], 8).unwrap(), [tag; 4]);
                }
            });
        }
    });
    // the reads are done: what is open is what the slots hold, and that is within the limit
    assert!(pooled_files(&pool) <= 1, "{} files in the slots, the limit is 1", pooled_files(&pool));
    assert_eq!(pool.open_files(), pooled_files(&pool), "a file that no slot and no read holds is still open");
    assert_eq!(pool.pooled.load(Ordering::Relaxed), pooled_files(&pool), "the count of the pool is off for good");
    drop(readers);
    assert_eq!((pool.open_files(), pool.pooled.load(Ordering::Relaxed)), (0, 0));
}

#[test]
fn two_threads_open_the_file_of_one_reader() {
    for _ in 0..sized(1_000, 10) {
        let (fs, pool) = (MemFs::default(), FilePool::new(1));
        let reader = bare_reader(&fs, &pool, 7, 1);
        pool.close(&reader.slot);
        assert_eq!(pool.open_files(), 0);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let handle = reader.handle().unwrap();
                    assert_eq!(handle.file.read_exact_at(vec![0; 2], 0).unwrap(), [7; 2]);
                });
            }
        });
        // one opened it and the other used that file, or both opened it and the second replaced the first
        assert!((2..=3).contains(&fs.opened.load(Ordering::Relaxed)));
        assert_eq!((pool.open_files(), pooled_files(&pool), pool.pooled.load(Ordering::Relaxed)), (1, 1, 1));
        drop(reader);
        assert_eq!((pool.open_files(), pool.pooled.load(Ordering::Relaxed)), (0, 0));
    }
}

#[test]
fn readers_registered_at_once_are_all_known_to_the_pool() {
    // a slot lost from the list could never be closed: lowering the limit must reach every file
    for _ in 0..sized(500, 6) {
        let (fs, pool) = (MemFs::default(), FilePool::new(64));
        let gone = bare_reader(&fs, &pool, 100, 1);
        let readers: Vec<SegmentReader<MemFs>> = std::thread::scope(|scope| {
            let makers: Vec<_> = (0..3u8)
                .map(|maker| {
                    let (fs, pool) = (&fs, &pool);
                    scope.spawn(move || (0..2).map(|n| bare_reader(fs, pool, maker * 2 + n, 1)).collect::<Vec<_>>())
                })
                .collect();
            // a reader that goes away while others come
            drop(gone);
            makers.into_iter().flat_map(|maker| maker.join().unwrap()).collect()
        });
        assert_eq!((pool.open_files(), pooled_files(&pool)), (6, 6));
        pool.set_limit(1);
        assert_eq!((pool.open_files(), pooled_files(&pool), pool.pooled.load(Ordering::Relaxed)), (1, 1, 1));
        readers.iter().for_each(|reader| _ = reader.handle().unwrap());
        assert_eq!(pool.open_files(), 1);
    }
}

#[test]
fn the_limit_is_lowered_under_reads() {
    let (fs, pool) = (MemFs::default(), FilePool::new(3));
    let readers = [bare_reader(&fs, &pool, 1, 1), bare_reader(&fs, &pool, 2, 1), bare_reader(&fs, &pool, 3, 1)];
    let rounds = sized(10_000, 20);
    std::thread::scope(|scope| {
        for (reader, tag) in readers.iter().zip([1u8, 2, 3]) {
            scope.spawn(move || {
                for _ in 0..rounds {
                    assert_eq!(reader.handle().unwrap().file.read_exact_at(vec![0; 1], 0).unwrap(), [tag]);
                }
            });
        }
        scope.spawn(|| {
            for round in 0..rounds {
                pool.set_limit(1 + round % 3);
            }
            pool.set_limit(2);
        });
    });
    // quiet again: one more opening by one thread brings the pool within its limit
    readers.iter().for_each(|reader| _ = reader.handle().unwrap());
    assert!(pooled_files(&pool) <= 2);
    assert_eq!((pool.open_files(), pool.pooled.load(Ordering::Relaxed)), (pooled_files(&pool), pooled_files(&pool)));
}

#[test]
#[cfg_attr(miri, ignore = "zstd (C code): Miri cannot run it")]
fn threads_read_rows_while_blocks_and_files_come_and_go() {
    // the whole read path: real segments in memory, one file open at a time, a cache of a few blocks
    let shared = words();
    let frame = filled(&shared, 300);
    let bytes = frame.with_inner(|inner| encode_segment(inner, WriteOptions { block_rows: 32, zstd_level: 3 })).unwrap();
    let (fs, pool) = (MemFs::default(), FilePool::new(1));
    let readers: Vec<_> = (0..2)
        .map(|n| {
            let path = PathBuf::from(format!("{n}.seg"));
            fs.put(&path, bytes.clone());
            SegmentReader::open(&fs, &path, 5, &pool).unwrap().with_own_cache(2_000)
        })
        .collect();
    let expected: Vec<_> = (0..300).map(|row| frame.row(row).unwrap()).collect();
    std::thread::scope(|scope| {
        for thread in 0..4usize {
            let (readers, expected, frame, shared) = (&readers, &expected, &frame, &shared);
            scope.spawn(move || {
                for step in 0..3_000 {
                    let row = (step * 37 + thread * 11) % 300;
                    let reader = &readers[(step + thread) % 2];
                    assert_eq!(reader.row(frame.schema(), shared, row as u64).unwrap(), expected[row], "row {row}");
                }
            });
        }
    });
    assert!(pool.open_files() <= 1);
    assert!(fs.opened.load(Ordering::Relaxed) > 2, "the files were closed and opened again");
    readers.iter().for_each(|reader| reader.verify().unwrap());
}
