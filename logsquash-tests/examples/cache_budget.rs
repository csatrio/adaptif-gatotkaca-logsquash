//! What a limit on the cache costs in reads and saves in memory, phase by phase: builds one sealed store of synthetic
//! log rows (the rows of `benches/store.rs`, segments of 10,000 rows, zstd level 3) in a temporary folder, copies it
//! to make the "days" of a process that keeps a store per day, and then, for each limit, opens every day read-only and
//! reads random rows of all of them, three times over.
//!
//! The limits: `unbounded` (`CacheOptions::store_bytes` `None`, the default until 0.9), `default` (256 MiB a store),
//! `budget:<MiB>` (one `CacheBudget` of that much for all the stores) and `store:<MiB>` (that much for each store).
//! The reads: `recent` (nine of ten in the last tenth of the rows of each store, the others anywhere) or `uniform`.
//!
//! Each phase prints one line (`common/measure.rs`): the instructions and cycles of the thread, its CPU time, the
//! wall-clock time, the peak of the Rust allocator and of the anonymous memory of the process above their level at the
//! start of the phase; then the reads, the instructions and the CPU time of one read, and what the caches hold at the
//! end. `pass1` reads into empty caches; `pass2` and `pass3` are the repeated read. Compare by the instructions and
//! the memory: the other figures move with the load of the machine. Run it with `just bench-cache`, or:
//!
//! ```text
//! cargo run --release --example cache_budget -- [days] [rows per day] [reads per pass] [recent|uniform] [limit]...
//! ```
//!
//! The defaults are 8 days of 200,000 rows (278 MiB when everything is kept), 100,000 reads a pass, `recent`, and the
//! limits `unbounded default budget:128`.

#[path = "common/measure.rs"]
mod measure;

use adaptif_gatotkaca_logsquash::{CacheBudget, CacheOptions, Column, ColumnType, Schema, Store, StoreOptions, Value};
use measure::{Counting, measure};
use std::hint::black_box;
use std::path::Path;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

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

/// A sealed store of `rows` rows in segments of 10,000, in `dir`.
fn build(dir: &Path, rows: u64) {
    let schema = Schema::new(vec![
        Column::new("id", ColumnType::I64).index_equality(),
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("msg", ColumnType::String).index_words().case_insensitive(),
        Column::new("data", ColumnType::String).json_escapes().index_words(),
    ])
    .unwrap();
    let store = Store::create(dir, StoreOptions { zstd_level: 3, segment_rows: 10_000, ..StoreOptions::default() }).unwrap();
    let frame = store.create_frame("logs", schema).unwrap();
    let mut rng = Rng(7);
    for i in 0..rows {
        let (level, msg, data, id, ts) = row(i, &mut rng);
        frame.push_row(&[Value::I64(id), Value::Str(&ts), Value::Str(&level), Value::Str(&msg), Value::Str(&data)]).unwrap();
        if i % 1000 == 999 {
            store.commit_if_full().unwrap();
        }
    }
    store.seal().unwrap();
}

fn main() {
    let usage = "cache_budget [days] [rows per day] [reads per pass] [recent|uniform] [unbounded|default|budget:<MiB>|store:<MiB>]...";
    let mut args = std::env::args().skip(1);
    let days: usize = args.next().map_or(8, |n| n.parse().expect(usage));
    let rows: u64 = args.next().map_or(200_000, |n| n.parse().expect(usage));
    let reads: u64 = args.next().map_or(100_000, |n| n.parse().expect(usage));
    let recent = match args.next().as_deref() {
        Some("recent") | None => true,
        Some("uniform") => false,
        _ => panic!("{usage}"),
    };
    let mut limits: Vec<String> = args.collect();
    if limits.is_empty() {
        limits = ["unbounded", "default", "budget:128"].map(str::to_owned).to_vec();
    }

    let root = tempfile::tempdir().unwrap();
    let day = |at: usize| root.path().join(format!("day-{at}"));
    println!("days={days} rows_per_day={rows} reads_per_pass={reads} reads={}", if recent { "recent" } else { "uniform" });
    let (built, ()) = measure(|| build(&day(0), rows));
    built.print("build_one_day", "");
    for at in 1..days {
        std::fs::create_dir(day(at)).unwrap();
        for file in std::fs::read_dir(day(0)).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), day(at).join(file.file_name())).unwrap();
        }
    }

    let mib = |text: &str| text.parse::<usize>().expect(usage) << 20;
    for limit in &limits {
        let (cache, budget) = match limit.split_once(':') {
            None if limit == "unbounded" => (CacheOptions { store_bytes: None, ..CacheOptions::default() }, None),
            None if limit == "default" => (CacheOptions::default(), None),
            Some(("store", bytes)) => (CacheOptions { store_bytes: Some(mib(bytes)), ..CacheOptions::default() }, None),
            Some(("budget", bytes)) => (CacheOptions { store_bytes: None, ..CacheOptions::default() }, Some(CacheBudget::new(mib(bytes)))),
            _ => panic!("{usage}"),
        };
        let options = StoreOptions { cache, cache_budget: budget.clone(), ..StoreOptions::default() };
        let (opened, stores) =
            measure(|| (0..days).map(|at| Store::open_read_only(day(at), options.clone()).unwrap()).collect::<Vec<Store>>());
        opened.print(&format!("{limit}/open"), "");
        let frames: Vec<_> = stores.iter().map(|store| store.frame("logs").unwrap()).collect();
        let mut rng = Rng(5);
        for pass in 1..=3 {
            let (cost, ()) = measure(|| {
                for _ in 0..reads {
                    let at = rng.next() as usize % frames.len();
                    let row =
                        if recent && !rng.next().is_multiple_of(10) { rows - 1 - rng.next() % (rows / 10) } else { rng.next() % rows };
                    black_box(frames[at].row(row).unwrap());
                }
            });
            let kept: usize = stores.iter().map(Store::cached_bytes).sum();
            cost.print(
                &format!("{limit}/pass{pass}"),
                &format!(
                    "reads={reads} instructions_per_read={} cpu_us_per_read={:.2} cached_mib={} budget_mib={} rss_anon_mib={}",
                    cost.instructions.map_or_else(|| "n/a".to_owned(), |all| (all / reads).to_string()),
                    cost.cpu_seconds * 1e6 / reads as f64,
                    kept >> 20,
                    budget.as_ref().map_or_else(|| "none".to_owned(), |budget| (budget.cached_bytes() >> 20).to_string()),
                    measure::rss_anon() >> 20,
                ),
            );
        }
    }
}
