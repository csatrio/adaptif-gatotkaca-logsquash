//! The memory a reader takes: opens a sealed store in segments of 10,000 rows read-only, counts the rows that hold a
//! word and reads every 7th row. Run the read under a tool that reports the peak resident memory of a process. The
//! store is built by a run of its own, so that the figure is the reader's and not the writer's:
//!
//! ```text
//! cargo run --release --example reader_memory -- build /tmp/reader-memory 2000000
//! /usr/bin/time -v target/release/examples/reader_memory default /tmp/reader-memory      # `-l` on macOS
//! /usr/bin/time -v target/release/examples/reader_memory small /tmp/reader-memory
//! ```
//!
//! `build` writes 100,000 rows unless it is given a number. `default` reads with the default options; `small` with
//! `CacheOptions::small()` (indexes on demand, 64 MiB for the store), which differs from the default only on a store
//! whose blocks pass 64 MiB (about 350,000 of these rows); `tiny` with a store limit of 4 MiB. The rows are the
//! synthetic logs of `benches/store.rs`, written with zstd level 3.

use adaptif_gatotkaca_logsquash::{CacheOptions, Column, ColumnType, Query, Schema, Store, StoreOptions, Value};
use std::hint::black_box;
use std::path::Path;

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

fn options() -> StoreOptions {
    StoreOptions { zstd_level: 3, segment_rows: 10_000, ..StoreOptions::default() }
}

fn build(dir: &Path, rows: u64) {
    let store = Store::create(dir, options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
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
    let usage = "reader_memory <build|default|small|tiny> <folder> [rows to build]";
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect(usage);
    let dir = std::path::PathBuf::from(args.next().expect(usage));
    let options = match mode.as_str() {
        "build" => return build(&dir, args.next().map_or(ROWS, |rows| rows.parse().expect(usage))),
        "default" => options(),
        "small" => StoreOptions { cache: CacheOptions::small(), ..options() },
        "tiny" => {
            let cache = CacheOptions { store_bytes: Some(4 << 20), ..CacheOptions::small() };
            StoreOptions { cache, ..options() }
        }
        _ => panic!("{usage}"),
    };
    let store = Store::open_read_only(&dir, options).unwrap();
    let frame = store.frame("logs").unwrap();
    let matches = frame.count(&Query::new().word(3, "rejected")).unwrap();
    let mut read = 0u64;
    for row in (0..frame.len().unwrap()).step_by(7) {
        black_box(frame.row(row).unwrap());
        read += 1;
    }
    println!("{matches} matches, {read} rows read, {} bytes kept", store.cached_bytes());
}
