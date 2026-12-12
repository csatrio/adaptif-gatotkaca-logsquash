//! Readers alone on one store: how many reads N threads get through when nothing else runs (no writer, no committer).
//! It is the quiet figure that a speed change of the read path is judged by (`docs/run/optimization/01-measure.md`,
//! removed; in git history at d6fa0df).
//!
//! ```text
//! cargo run --release --example readers -- <seconds> <threads,threads,..> <row|page|scan> [sealed|writable]
//! ```
//!
//! It makes a store in a temporary folder with 100,000 committed rows of the synthetic logs of `benches/store.rs`
//! (zstd level 3, the other options at their defaults). `sealed` (the default) seals it and opens it read-only;
//! `writable` reads through the store that wrote it. Then, for each number of threads, the threads start together and
//! each repeats one read for `seconds`:
//!
//! - `row`: one random row (`Frame::row`);
//! - `page`: the first page of 50 of the rows whose level is `ERROR`, newest id first (`Frame::search_page`);
//! - `scan`: the count of the rows whose message holds the phrase `attempt 3` (`Frame::count`).
//!
//! One line per number of threads goes to stdout, and nothing else: `readers=<N> mix=<mix> reads_per_s=<reads>`.
//! Every thread reads the same rows in every run (its generator starts from its number).
//!
//! The file uses only calls that 0.4.0 has, so one file measures a change before and after.

use adaptif_gatotkaca_logsquash::{Column, ColumnType, OrderBy, Page, Query, Schema, Store, StoreOptions, Value};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const ROWS: u64 = 100_000;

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

#[derive(Clone, Copy, PartialEq)]
enum Mix {
    Row,
    Page,
    Scan,
}

fn main() {
    let usage = "readers <seconds> <threads,threads,..> <row|page|scan> [sealed|writable]";
    let mut args = std::env::args().skip(1);
    let seconds: u64 = args.next().and_then(|arg| arg.parse().ok()).expect(usage);
    let threads: Vec<usize> = args.next().expect(usage).split(',').map(|n| n.parse().expect(usage)).collect();
    let (mix, name) = match args.next().as_deref() {
        Some("row") => (Mix::Row, "row"),
        Some("page") => (Mix::Page, "page"),
        Some("scan") => (Mix::Scan, "scan"),
        _ => panic!("{usage}"),
    };
    let sealed = match args.next().as_deref() {
        Some("sealed") | None => true,
        Some("writable") => false,
        Some(_) => panic!("{usage}"),
    };

    let dir = tempfile::tempdir().unwrap();
    let options = StoreOptions { zstd_level: 3, ..StoreOptions::default() };
    let mut store = Store::create(dir.path(), options.clone()).unwrap();
    {
        let frame = store.create_frame("logs", schema()).unwrap();
        let mut rng = Rng(7);
        for i in 0..ROWS {
            let (level, msg, data, id, ts) = row(i, &mut rng);
            frame.push_row(&[Value::I64(id), Value::Str(&ts), Value::Str(&level), Value::Str(&msg), Value::Str(&data)]).unwrap();
            if i % 1000 == 999 {
                store.commit_if_full().unwrap();
            }
        }
        store.commit().unwrap();
    }
    if sealed {
        store.seal().unwrap();
        drop(store);
        store = Store::open_read_only(dir.path(), options).unwrap();
    }
    let frame = store.frame("logs").unwrap();

    for &count in &threads {
        let stop = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(count + 1));
        let readers: Vec<_> = (0..count)
            .map(|n| {
                let (frame, stop, start) = (frame.clone(), stop.clone(), start.clone());
                std::thread::spawn(move || {
                    let errors = Query::new().equals(2, Value::Str("ERROR"));
                    let page = Page { order_by: Some(OrderBy { column: 0, descending: true }), offset: 0, limit: 50 };
                    let phrase = Query::new().phrase(3, "attempt 3");
                    let mut rng = Rng(0x9E37_79B9 + n as u64);
                    let mut reads = 0u64;
                    start.wait();
                    while !stop.load(Ordering::Relaxed) {
                        match mix {
                            Mix::Row => _ = black_box(frame.row(rng.next() % ROWS).unwrap()),
                            Mix::Page => _ = black_box(frame.search_page(&errors, &page).unwrap()),
                            Mix::Scan => _ = black_box(frame.count(&phrase).unwrap()),
                        }
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        start.wait();
        let began = Instant::now();
        std::thread::sleep(Duration::from_secs(seconds));
        stop.store(true, Ordering::Relaxed);
        let reads: u64 = readers.into_iter().map(|reader| reader.join().unwrap()).sum();
        let per_second = (reads as f64 / began.elapsed().as_secs_f64()) as u64;
        println!("readers={count} mix={name} reads_per_s={per_second}");
    }
}
