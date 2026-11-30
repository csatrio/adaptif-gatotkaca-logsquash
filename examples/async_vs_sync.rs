//! Compares the reads of a blocking `Store` with those of an `AsyncStore` on the same folder.
//!
//! ```text
//! cargo run --release --example async_vs_sync [rows]
//! ```
//!
//! It writes a store of `rows` rows (default 200,000) in four segments into a temporary folder, twice: with the default
//! row-heap block of 1 MiB and with 64 KiB (more blocks per segment, so more loads per query). Each row goes into two
//! dataframes: `indexed` (word and equality indexes) and `plain` (no index, so a query scans).
//!
//! What is measured, for `Store<StdFs>` and for `AsyncStore<PoolFs>` driven by the `block_on` below (a thread that
//! parks until it is woken; the file calls run on the two threads of the process-wide pool):
//!
//! - `row`: the read of one row. Cold: the first read of a row whose blocks the store has not read (rows far apart, on
//!   a store just opened). Warm: the same rows again, from the block cache.
//! - `count` of a word query and of a phrase query on `indexed`, and of the word query on `plain` (a scan). Cold: on a
//!   store just opened. Warm: again on the same store.
//!
//! "Cold" is cold for the store, not for the machine: the files were just written, so the operating system has them in
//! its page cache and no call waits for a disk. That is the case where the cost of going through the pool, and of
//! evaluating a segment again after a block was missing, shows most. Opening the store is not in any figure.

use adaptif_gatotkaca_logsquash::{AsyncStore, Column, ColumnType, Query, Schema, Store, StoreOptions, Value};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

/// Wakes the thread that runs `block_on`.
struct ThreadWaker {
    thread: std::thread::Thread,
    woken: AtomicBool,
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Runs a future on this thread: all the executor an `AsyncStore` needs.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let state = Arc::new(ThreadWaker { thread: std::thread::current(), woken: AtomicBool::new(false) });
    let waker = Waker::from(state.clone());
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        while !state.woken.swap(false, Ordering::AcqRel) {
            std::thread::park();
        }
    }
}

const SEGMENTS: u64 = 4;
const HOSTS: u64 = 40;
const TAILS: [&str; 8] = [
    "completed in time",
    "failed with a connection timeout after three retries",
    "was redirected to the fallback upstream",
    "completed in time",
    "returned a cached response for the anonymous session",
    "failed validation of the request body: field amount is missing",
    "completed in time",
    "was throttled by the rate limiter of the tenant",
];

fn schema(indexed: bool) -> Schema {
    let level = Column::new("level", ColumnType::String);
    let msg = Column::new("msg", ColumnType::String);
    let columns = vec![
        Column::new("ts", ColumnType::TimestampMs),
        if indexed { level.index_equality() } else { level },
        Column::new("status", ColumnType::U16),
        if indexed { msg.index_words().case_insensitive() } else { msg },
    ];
    Schema::new(columns).expect("a valid schema")
}

/// A line of a made-up service log: about 150 bytes, a quarter of them with the word `timeout`.
fn line(i: u64) -> (&'static str, u16, String) {
    let level = ["INFO", "INFO", "WARN", "ERROR"][(i % 4) as usize];
    let status = [200u16, 200, 404, 503][((i / 3) % 4) as usize];
    let tail = TAILS[(i % 8) as usize];
    let (host, user, ms) = (i % HOSTS, (i * 7919) % 5000, (i * 31) % 900);
    let msg = format!(
        "request {i} GET /api/v2/orders/{}/items from host-{host} for user{user} took {ms} ms and {tail} (trace {:016x})",
        i % 977,
        i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    );
    (level, status, msg)
}

fn build(dir: &Path, options: &StoreOptions, rows: u64) {
    let store = Store::create(dir, options.clone()).expect("create");
    let indexed = store.create_frame("indexed", schema(true)).expect("frame");
    let plain = store.create_frame("plain", schema(false)).expect("frame");
    for i in 0..rows {
        let (level, status, msg) = line(i);
        let row = [Value::TimestampMs(1_700_000_000_000 + i as i64 * 20), Value::Str(level), Value::U16(status), Value::Str(&msg)];
        indexed.push_row(&row).expect("push");
        plain.push_row(&row).expect("push");
        if (i + 1) % (rows / SEGMENTS) == 0 {
            store.commit().expect("commit");
        }
    }
    store.seal().expect("seal");
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn timed<T>(call: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = call();
    (value, start.elapsed())
}

fn show(what: &str, blocking: Duration, asynchronous: Duration) {
    let ratio = asynchronous.as_secs_f64() / blocking.as_secs_f64().max(1e-12);
    println!("  {what:<44} {:>12.1} us {:>12.1} us {ratio:>8.2}x", blocking.as_secs_f64() * 1e6, asynchronous.as_secs_f64() * 1e6);
}

/// Rows far enough apart that each is in column blocks and (nearly always) a row-heap block no other sample is in.
fn sample_rows(rows: u64) -> Vec<u64> {
    (0..rows).step_by(8191).collect()
}

fn measure(dir: &Path, options: &StoreOptions, rows: u64) {
    const OPENS: usize = 7;
    let open_blocking = || Store::open_read_only(dir, options.clone()).expect("open");
    let open_async = || block_on(AsyncStore::open_read_only(dir, options.clone())).expect("open");
    let samples = sample_rows(rows);

    // one row, cold: every sample on each of OPENS stores that have read nothing
    let (mut cold_blocking, mut cold_async) = (Vec::new(), Vec::new());
    for _ in 0..OPENS {
        let frame = open_blocking().frame("indexed").expect("frame");
        for &row in &samples {
            cold_blocking.push(timed(|| frame.row(row).expect("row")).1);
        }
        let store = open_async();
        let frame = block_on(store.frame("indexed")).expect("frame");
        for &row in &samples {
            cold_async.push(timed(|| block_on(frame.row(row)).expect("row")).1);
        }
    }
    show("row, cold (median)", median(cold_blocking), median(cold_async));

    // one row, warm: the same rows, 2,000 times round
    const ROUNDS: u32 = 2_000;
    let frame = open_blocking().frame("indexed").expect("frame");
    let read_all = || samples.iter().map(|&row| frame.row(row).expect("row").len()).sum::<usize>();
    read_all();
    let blocking = timed(|| (0..ROUNDS).map(|_| read_all()).sum::<usize>()).1 / (ROUNDS * samples.len() as u32);
    let store = open_async();
    let frame = block_on(store.frame("indexed")).expect("frame");
    let read_all = || {
        block_on(async {
            let mut values = 0;
            for &row in &samples {
                values += frame.row(row).await.expect("row").len();
            }
            values
        })
    };
    read_all();
    let asynchronous = timed(|| (0..ROUNDS).map(|_| read_all()).sum::<usize>()).1 / (ROUNDS * samples.len() as u32);
    show("row, warm (mean)", blocking, asynchronous);

    let queries = [
        ("count, word, index", "indexed", Query::new().word(3, "timeout")),
        ("count, case-insensitive word, index", "indexed", Query::new().word_ci(3, "TIMEOUT")),
        ("count, phrase, index", "indexed", Query::new().phrase(3, "connection timeout after")),
        ("count, word + equals, index", "indexed", Query::new().word(3, "throttled").equals(1, Value::Str("ERROR"))),
        ("count, range of ts, no index", "plain", Query::new().range(0, Some(Value::TimestampMs(1_700_000_000_000)), None)),
        ("count, equals level, scan", "plain", Query::new().equals(1, Value::Str("ERROR"))),
        ("count, word, scan", "plain", Query::new().word(3, "timeout")),
        ("count, phrase, scan", "plain", Query::new().phrase(3, "connection timeout after")),
    ];
    for (name, frame_name, query) in queries {
        let (mut cold_blocking, mut cold_async, mut warm_blocking, mut warm_async) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut matches = (0, 0);
        for _ in 0..OPENS {
            let frame = open_blocking().frame(frame_name).expect("frame");
            let (found, took) = timed(|| frame.count(&query).expect("count"));
            cold_blocking.push(took);
            warm_blocking.push(timed(|| frame.count(&query).expect("count")).1);
            let store = open_async();
            let frame = block_on(store.frame(frame_name)).expect("frame");
            let (found_async, took) = timed(|| block_on(frame.count(&query)).expect("count"));
            cold_async.push(took);
            warm_async.push(timed(|| block_on(frame.count(&query)).expect("count")).1);
            matches = (found, found_async);
        }
        assert_eq!(matches.0, matches.1, "{name}: the two stores disagree");
        show(&format!("{name}, cold [{} rows]", matches.0), median(cold_blocking), median(cold_async));
        show(&format!("{name}, warm"), median(warm_blocking), median(warm_async));
    }
}

fn main() {
    let rows: u64 = std::env::args().nth(1).map_or(200_000, |arg| arg.parse().expect("a number of rows"));
    assert!(rows >= SEGMENTS, "at least {SEGMENTS} rows");
    for row_heap_block_bytes in [1usize << 20, 64 << 10] {
        // level 3: the store is written faster; what is compared here does not depend on the level much
        let options =
            StoreOptions { zstd_level: 3, segment_rows: (rows / SEGMENTS) as usize, row_heap_block_bytes, ..StoreOptions::default() };
        let dir = tempfile::tempdir().expect("a temporary folder");
        let took = timed(|| build(dir.path(), &options, rows)).1;
        let store = Store::open_read_only(dir.path(), options.clone()).expect("open");
        println!(
            "{rows} rows in {SEGMENTS} segments, row-heap blocks of {} KiB: {:.1} MiB on disk, written in {:.1} s",
            row_heap_block_bytes >> 10,
            store.disk_bytes().expect("size") as f64 / f64::from(1 << 20),
            took.as_secs_f64()
        );
        drop(store);
        println!("  {:<44} {:>15} {:>15} {:>9}", "", "Store<StdFs>", "AsyncStore<PoolFs>", "ratio");
        measure(dir.path(), &options, rows);
        println!();
    }
}
