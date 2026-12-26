//! What a commit takes of memory beyond the rows it writes (DESIGN.md decision 215), counted by an allocator that
//! wraps the system's: the bytes this crate's Rust code asks for. zstd allocates with `malloc`, outside this count;
//! its contexts are bounded by a test of `codec.rs`.
//!
//! One test only: the count is the process's, so nothing else may allocate while it is taken.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use adaptif_gatotkaca_logsquash::{Column, ColumnType, CommitPolicy, PendingMode, Query, Schema, Store, StoreOptions, Value};

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn add(size: usize) {
    let now = NOW.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every call goes to `System` unchanged; the counters are atomics.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        // SAFETY: the caller's contract is the one of `System.alloc`
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller's contract is the one of `System.dealloc`
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            add(new_size - layout.size());
        } else {
            NOW.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: the caller's contract is the one of `System.realloc`
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most bytes that were allocated at one moment of `run` beyond those allocated when it began.
fn peak_of<R>(run: impl FnOnce() -> R) -> (usize, R) {
    let before = NOW.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let result = run();
    (PEAK.load(Ordering::Relaxed).saturating_sub(before), result)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const ROWS: u64 = 2_000;
const WORDS_PER_ROW: usize = 300;

/// A text of 300 words out of 5,000, different in every row: about 2 KB, as an event of a few KB has.
fn text(rng: &mut Rng, out: &mut String) {
    out.clear();
    for _ in 0..WORDS_PER_ROW {
        let word = rng.next() % 5_000;
        out.push_str(["alpha", "Beta", "gamma", "Delta"][(word % 4) as usize]);
        out.push_str(&word.to_string());
        out.push(' ');
    }
}

fn filled(pending: PendingMode) -> (tempfile::TempDir, Store) {
    let schema = Schema::new(vec![
        Column::new("seq", ColumnType::U64),
        Column::new("run", ColumnType::I64).index_equality(),
        Column::new("text", ColumnType::String).index_words().case_insensitive(),
    ])
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let options = StoreOptions {
        zstd_level: 3,
        pending,
        // the index file as it is built: its bytes on disk are the bytes the build has to hold
        compress_indexes: false,
        commit_policy: CommitPolicy { max_bytes: u64::MAX, max_age: None },
        ..StoreOptions::default()
    };
    let store = Store::create(dir.path(), options).unwrap();
    let frame = store.create_frame("events", schema).unwrap();
    let (mut rng, mut body) = (Rng(3), String::new());
    for seq in 0..ROWS {
        text(&mut rng, &mut body);
        frame.push_row(&[Value::U64(seq), Value::I64((seq % 4) as i64), Value::Str(&body)]).unwrap();
    }
    (dir, store)
}

#[test]
#[cfg_attr(miri, ignore = "real files and zstd (C code): Miri runs neither")]
fn a_commit_and_a_search_of_pending_rows_hold_little_more_than_the_index_they_build() {
    for pending in [PendingMode::Memory, PendingMode::Mapped] {
        let (dir, store) = filled(pending);
        let frame = store.frame("events").unwrap();
        // a search of the pending rows builds their index in memory, and keeps it for the next search
        let (search_peak, found) = peak_of(|| frame.count(&Query::new().word_ci(2, "ALPHA4")).unwrap());
        assert!(found > 0);
        let (commit_peak, ()) = peak_of(|| store.commit().unwrap());
        let index_bytes = std::fs::metadata(dir.path().join("f0-000000.idx")).unwrap().len() as usize;
        let segment_bytes = std::fs::metadata(dir.path().join("f0-000000.seg")).unwrap().len() as usize;
        // The index, the lists it is put together from (the bytes of the file, once more) and the keys of the lists.
        // Until 0.9.0 both took 24 times the index (33 MB for these rows): a vector of row numbers for each word, and
        // the words of every row, held to the end.
        let limit = 3 * index_bytes;
        assert!(segment_bytes < index_bytes * 2, "the rows changed: the limit below is that of the index");
        assert!(search_peak <= limit, "{pending:?}: a search of pending rows took {search_peak} bytes for an index of {index_bytes}");
        assert!(commit_peak <= limit, "{pending:?}: the commit took {commit_peak} bytes for an index of {index_bytes}");
    }
}
