//! The memory a commit takes: pushes 100,000 rows of the synthetic logs of `benches/store.rs` into a new store in a
//! temporary folder and, unless told not to, commits them. Run it under a tool that reports the peak resident memory
//! of a process, once with and once without the commit; the difference is what the commit adds.
//!
//! ```text
//! /usr/bin/time -l cargo run --release --example commit_memory -- commit        # macOS; `-v` with GNU time
//! /usr/bin/time -l cargo run --release --example commit_memory -- push-only
//! ```
//!
//! A third argument `memory` keeps the pending rows in memory (`PendingMode::Memory`) instead of in mapped files; the
//! other options are the defaults (zstd level 19, indexes on). The file uses only calls that 0.2.2 has too.

use adaptif_gatotkaca_logsquash::{Column, ColumnType, PendingMode, Schema, Store, StoreOptions, Value};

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

fn main() {
    let mut args = std::env::args().skip(1);
    let commit = match args.next().as_deref() {
        Some("commit") | None => true,
        Some("push-only") => false,
        Some(other) => panic!("`commit` or `push-only`, not `{other}`"),
    };
    let pending = match args.next().as_deref() {
        Some("memory") => PendingMode::Memory,
        Some("mapped") | None => PendingMode::Mapped,
        Some(other) => panic!("`mapped` or `memory`, not `{other}`"),
    };

    let schema = Schema::new(vec![
        Column::new("id", ColumnType::I64).index_equality(),
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("msg", ColumnType::String).index_words().case_insensitive(),
        Column::new("data", ColumnType::String).json_escapes().index_words(),
    ])
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), StoreOptions { pending, ..StoreOptions::default() }).unwrap();
    let frame = store.create_frame("logs", schema).unwrap();
    let mut rng = Rng(7);
    for i in 0..ROWS {
        let (level, msg, data, id, ts) = row(i, &mut rng);
        frame.push_row(&[Value::I64(id), Value::Str(&ts), Value::Str(&level), Value::Str(&msg), Value::Str(&data)]).unwrap();
    }
    if commit {
        store.commit().unwrap();
        println!("{ROWS} rows committed, {} bytes on disk", store.disk_bytes().unwrap());
    } else {
        println!("{ROWS} rows pushed, {} bytes pending", store.pending_bytes());
    }
}
