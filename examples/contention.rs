//! Readers against one writer on one store: how many reads N threads get through while one thread pushes rows and one
//! thread commits.
//!
//! ```text
//! cargo run --release --example contention [seconds] [rows per second] [readers,readers,..] [both|row|search]
//! ```
//!
//! For each number of reader threads (default `1,2,4,8`) it makes a store in a temporary folder with 100,000 committed
//! rows of the synthetic logs of `benches/store.rs` (zstd level 3, the other options at their defaults), then runs for
//! `seconds` (default 5):
//!
//! - N reader threads, each in a loop: read one random committed row (`Frame::row`) and count the rows that hold a word
//!   (`Frame::count` of a word query on an indexed column; it covers the pending rows too). One such pair is one read.
//!   The last argument leaves one of the two out: `row` reads rows only, `search` counts only.
//! - one thread that pushes rows: as fast as it can when `rows per second` is 0 (the default), otherwise at that rate
//!   (a row is pushed when it is due; a writer that falls behind catches up);
//! - one thread that calls `commit_if_due` every 10 ms (a commit at 100,000 pending rows).
//!
//! All threads start together. Every thread counts for itself; the counts are added up at the end. Printed per N: reads
//! per second in total, the slowest and the fastest reader, pushes per second and the commits made.
//!
//! Read the figures with this in mind: a search covers the pending rows, and a reader builds an index of them again
//! when they have grown, so the cost of a search grows with the rows the writer pushed. With an unpaced writer a
//! version that pushes faster gives its readers more to search; pace the writer to compare the readers of two versions
//! on the same work, and use `row` to see the reads that depend on no pending row.
//!
//! The file uses only calls that 0.2.2 has too, so the same file measures both versions.

use adaptif_gatotkaca_logsquash::{Column, ColumnType, Query, Schema, Store, StoreOptions, Value};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const COMMITTED_ROWS: u64 = 100_000;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const LEVELS: [&str; 4] = ["INFO", "INFO", "WARN", "ERROR"];
const VERBS: [&str; 8] = ["fetched", "stored", "rejected", "retried", "compiled", "queued", "dropped", "resolved"];
const NOUNS: [&str; 8] = ["request", "session", "bundle", "message", "record", "token", "query", "snapshot"];
const HOSTS: [&str; 5] = ["web-1", "web-2", "worker-a", "worker-b", "db-main"];

/// One synthetic log row, as in `benches/store.rs`: (level, message, JSON data, id, timestamp text).
fn row(i: u64, rng: &mut Rng) -> (String, String, String, i64, String) {
    let level = LEVELS[rng.next() as usize % LEVELS.len()];
    let msg = format!(
        "{} {} {} on {} in {}ms (attempt {}) user{}",
        VERBS[rng.next() as usize % 8],
        NOUNS[rng.next() as usize % 8],
        rng.next() % 5000,
        HOSTS[rng.next() as usize % 5],
        rng.next() % 900,
        rng.next() % 4,
        rng.next() % 300
    );
    let uuid = format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        rng.next() as u32,
        rng.next() as u16,
        rng.next() as u16,
        rng.next() as u16,
        rng.next()
    );
    let payload =
        if i.is_multiple_of(50) { format!(",\"blob\":\"{}\"", "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo".repeat(40)) } else { String::new() };
    let data =
        format!("{{\"uuid\":\"{uuid}\",\"tokens\":{},\"note\":\"line one\\nline two {}\"{payload}}}", rng.next() % 4000, rng.next() % 20);
    let ts = format!("2026-11-18T{:02}:{:02}:{:02}.{:03}Z", (i / 3600) % 24, (i / 60) % 60, i % 60, rng.next() % 1000);
    (level.to_owned(), msg, data, i as i64, ts)
}

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("id", ColumnType::I64).index_equality(),
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("msg", ColumnType::String).index_words().case_insensitive(),
        Column::new("data", ColumnType::String).json_escapes().index_words(),
    ])
    .unwrap()
}

struct Outcome {
    reads: Vec<u64>,
    pushes: u64,
    commits: u64,
    seconds: f64,
}

fn run(readers: usize, duration: Duration, rate: u64, rows_read: bool, searches: bool) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::create(dir.path(), StoreOptions { zstd_level: 3, ..StoreOptions::default() }).unwrap());
    let frame = store.create_frame("logs", schema()).unwrap();
    let mut rng = Rng(7);
    for i in 0..COMMITTED_ROWS {
        let (level, msg, data, id, ts) = row(i, &mut rng);
        frame.push_row(&[Value::I64(id), Value::Str(&ts), Value::Str(&level), Value::Str(&msg), Value::Str(&data)]).unwrap();
    }
    store.commit().unwrap();
    // the rows the writer will push, made before the clock starts (they are pushed again from the start if they run out)
    let rows: Vec<_> = (COMMITTED_ROWS..COMMITTED_ROWS + 200_000).map(|i| row(i, &mut rng)).collect();

    let stop = Arc::new(AtomicBool::new(false));
    let start = Arc::new(Barrier::new(readers + 3));

    let reader_threads: Vec<_> = (0..readers)
        .map(|n| {
            let (frame, stop, start) = (frame.clone(), stop.clone(), start.clone());
            std::thread::spawn(move || {
                let query = Query::new().word(3, "rejected");
                let mut rng = Rng(1000 + n as u64);
                let mut reads = 0u64;
                start.wait();
                while !stop.load(Ordering::Relaxed) {
                    if rows_read {
                        black_box(frame.row(rng.next() % COMMITTED_ROWS).unwrap());
                    }
                    if searches {
                        black_box(frame.count(&query).unwrap());
                    }
                    reads += 1;
                }
                reads
            })
        })
        .collect();

    let pusher = {
        let (frame, stop, start) = (frame.clone(), stop.clone(), start.clone());
        std::thread::spawn(move || {
            let mut pushes = 0u64;
            start.wait();
            let began = Instant::now();
            'run: loop {
                for (level, msg, data, id, ts) in &rows {
                    if stop.load(Ordering::Relaxed) {
                        break 'run;
                    }
                    // the moment this row is due (no pace: `None`); a writer that is late does not sleep and so catches up
                    if let Some(after) = (pushes * 1_000_000_000).checked_div(rate) {
                        let due = began + Duration::from_nanos(after);
                        let now = Instant::now();
                        if due > now {
                            std::thread::sleep(due - now);
                        }
                    }
                    frame.push_row(&[Value::I64(*id), Value::Str(ts), Value::Str(level), Value::Str(msg), Value::Str(data)]).unwrap();
                    pushes += 1;
                }
            }
            pushes
        })
    };

    let committer = {
        let (store, stop, start) = (store.clone(), stop.clone(), start.clone());
        std::thread::spawn(move || {
            let mut commits = 0u64;
            start.wait();
            while !stop.load(Ordering::Relaxed) {
                if store.commit_if_due().unwrap().is_some() {
                    commits += 1;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            commits
        })
    };

    start.wait();
    let began = Instant::now();
    std::thread::sleep(duration);
    stop.store(true, Ordering::Relaxed);
    // the readers stop within one read; the time they ran is taken when the last one is back
    let reads: Vec<u64> = reader_threads.into_iter().map(|thread| thread.join().unwrap()).collect();
    let seconds = began.elapsed().as_secs_f64();
    let pushes = pusher.join().unwrap();
    let commits = committer.join().unwrap();
    Outcome { reads, pushes, commits, seconds }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let seconds: u64 = args.next().map_or(5, |arg| arg.parse().expect("seconds"));
    let rate: u64 = args.next().map_or(0, |arg| arg.parse().expect("rows per second (0: unpaced)"));
    let readers: Vec<usize> =
        args.next().map_or_else(|| vec![1, 2, 4, 8], |arg| arg.split(',').map(|n| n.parse().expect("a number of readers")).collect());
    let (rows_read, searches) = match args.next().as_deref() {
        Some("both") | None => (true, true),
        Some("row") => (true, false),
        Some("search") => (false, true),
        Some(other) => panic!("`both`, `row` or `search`, not `{other}`"),
    };

    let pace = if rate == 0 { "unpaced".to_owned() } else { format!("paced at {rate} rows/s") };
    let mix = match (rows_read, searches) {
        (true, true) => "one row and one count",
        (true, false) => "one row",
        _ => "one count",
    };
    println!("{seconds} s per run, writer {pace}, a read is {mix}, {COMMITTED_ROWS} committed rows at the start");
    println!("{:>7} {:>12} {:>14} {:>14} {:>12} {:>8}", "readers", "reads/s", "slowest/s", "fastest/s", "pushes/s", "commits");
    for readers in readers {
        let outcome = run(readers, Duration::from_secs(seconds), rate, rows_read, searches);
        let per_second = |count: u64| (count as f64 / outcome.seconds).round() as u64;
        println!(
            "{:>7} {:>12} {:>14} {:>14} {:>12} {:>8}",
            readers,
            per_second(outcome.reads.iter().sum()),
            per_second(outcome.reads.iter().copied().min().unwrap_or(0)),
            per_second(outcome.reads.iter().copied().max().unwrap_or(0)),
            per_second(outcome.pushes),
            outcome.commits
        );
    }
}
