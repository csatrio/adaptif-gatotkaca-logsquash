//! What a commit costs, phase by phase, measured in the process: an event store of two frames (ids with equality
//! indexes, a text column with word indexes, a JSON column), rows of a few KB of text, the default options but for
//! the commit policy. The phases are the push of the rows, the first search of the pending rows (it builds their
//! index), the commit, and a search of the committed rows. Each prints one line: the instructions and cycles of the
//! thread, its CPU time, the wall-clock time, the peak of the Rust allocator and of the anonymous memory of the
//! process above their level at the start of the phase, and the bytes pending or on disk (`common/measure.rs`).
//! Compare two builds by their instructions and their memory: the other figures move with the load of the machine.
//!
//! It is how the figures of DESIGN.md decision 215 were taken, and it builds against 0.9.0 too. The text is made of
//! random words and compresses less than real logs, so the segment file, which a commit holds whole while it writes
//! it, is larger here. Run it with `just bench-commit`, or:
//!
//! ```text
//! cargo run --release --example commit_spike -- [rows] [text bytes per row] [zstd level] [mapped|memory]
//! ```

#[path = "common/measure.rs"]
mod measure;

use adaptif_gatotkaca_logsquash::{Column, ColumnType, CommitPolicy, PendingMode, Query, Schema, Store, StoreOptions, Value};
use measure::{Counting, measure};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const SYLLABLES: [&str; 16] = ["ka", "to", "ri", "en", "sa", "mu", "del", "vor", "an", "ix", "po", "lu", "che", "ba", "ni", "sto"];

/// A vocabulary of `count` made-up words.
fn vocabulary(count: usize, rng: &mut Rng) -> Vec<String> {
    (0..count).map(|_| (0..2 + rng.next() % 3).map(|_| SYLLABLES[rng.next() as usize % 16]).collect()).collect()
}

/// About `bytes` of text: words of the vocabulary (a few common, most rare), a path, a number or a hex id now and then.
fn text(bytes: usize, vocabulary: &[String], rng: &mut Rng, out: &mut String) {
    out.clear();
    while out.len() < bytes {
        match rng.next() % 16 {
            0 => out.push_str(&format!(
                "/src/{}/{}.rs:{} ",
                vocabulary[rng.next() as usize % 64],
                vocabulary[rng.next() as usize % 512],
                rng.next() % 900
            )),
            1 => out.push_str(&format!("{:08x}{:08x} ", rng.next() as u32, rng.next() as u32)),
            2 => out.push_str(&format!("{} ", rng.next() % 100_000)),
            3..=9 => out.push_str(&vocabulary[rng.next() as usize % 200]),
            _ => out.push_str(&vocabulary[rng.next() as usize % vocabulary.len()]),
        }
        out.push(if rng.next().is_multiple_of(12) { '\n' } else { ' ' });
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let rows: u64 = args.next().map_or(50_000, |n| n.parse().expect("rows"));
    let text_bytes: usize = args.next().map_or(3_000, |n| n.parse().expect("text bytes per row"));
    let zstd_level: i32 = args.next().map_or(19, |n| n.parse().expect("zstd level"));
    let pending = match args.next().as_deref() {
        Some("memory") => PendingMode::Memory,
        _ => PendingMode::Mapped,
    };

    let key = |name: &str| Column::new(name, ColumnType::String).index_equality();
    let messages = Schema::new(vec![
        Column::new("seq", ColumnType::U64),
        Column::new("ts", ColumnType::String),
        Column::new("project_id", ColumnType::I64).index_equality(),
        Column::new("user_id", ColumnType::I64).index_equality(),
        Column::new("run_id", ColumnType::I64).index_equality(),
        Column::new("attempt", ColumnType::U32).index_equality(),
        Column::new("run_seq", ColumnType::U64),
        key("kind"),
        Column::new("subtype", ColumnType::String),
        key("tool"),
        key("tool_use_id"),
        Column::new("parent_tool_use_id", ColumnType::String),
        Column::new("text", ColumnType::String).index_words().case_insensitive(),
        Column::new("data", ColumnType::String).json_escapes(),
    ])
    .unwrap();
    let signals = Schema::new(vec![
        Column::new("seq", ColumnType::U64),
        Column::new("ts", ColumnType::String),
        Column::new("run_id", ColumnType::I64).index_equality(),
        key("kind"),
        Column::new("data", ColumnType::String).json_escapes(),
    ])
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let options = StoreOptions {
        zstd_level,
        pending,
        // the example commits by hand
        commit_policy: CommitPolicy { max_bytes: u64::MAX, max_age: None },
        ..StoreOptions::default()
    };
    let store = Store::create(dir.path(), options).unwrap();
    let frames = [store.create_frame("run_message", messages).unwrap(), store.create_frame("run_signal", signals).unwrap()];

    let mut rng = Rng(7);
    let vocabulary = vocabulary(20_000, &mut rng);
    let (mut body, mut data) = (String::new(), String::new());
    println!("rows={rows} text_bytes={text_bytes} zstd_level={zstd_level} pending={pending:?}");
    let (push, ()) = measure(|| {
        for seq in 0..rows {
            let run = (seq % 4) as i64;
            let ts = format!("2026-12-26T{:02}:{:02}:{:02}.{:03}Z", (seq / 3600) % 24, (seq / 60) % 60, seq % 60, rng.next() % 1000);
            if seq % 10 == 9 {
                text(200, &vocabulary, &mut rng, &mut body);
                let data = format!("{{\"note\":{body:?}}}");
                frames[1]
                    .push_row(&[Value::U64(seq), Value::Str(&ts), Value::I64(run), Value::Str("progress"), Value::Str(&data)])
                    .unwrap();
                continue;
            }
            // a third of the text in the searched column, the rest in the JSON beside it
            text(text_bytes / 3, &vocabulary, &mut rng, &mut body);
            text(text_bytes - text_bytes / 3, &vocabulary, &mut rng, &mut data);
            let data = format!("{{\"type\":\"assistant\",\"message\":{{\"content\":{data:?}}},\"uuid\":\"{:016x}\"}}", rng.next());
            let tool_use = format!("toolu_{:016x}", rng.next());
            frames[0]
                .push_row(&[
                    Value::U64(seq),
                    Value::Str(&ts),
                    Value::I64(1),
                    Value::I64(2),
                    Value::I64(run),
                    Value::U32(1),
                    Value::U64(seq / 4),
                    Value::Str(["assistant", "user", "tool_result"][seq as usize % 3]),
                    Value::Null,
                    Value::Str(["Bash", "Read", "Edit", "Grep"][rng.next() as usize % 4]),
                    Value::Str(&tool_use),
                    Value::Null,
                    Value::Str(&body),
                    Value::Str(&data),
                ])
                .unwrap();
        }
    });
    push.print("push", &format!("pending_bytes={}", store.pending_bytes()));
    // the first search after a push builds the index of the pending rows in memory, and keeps it until the commit
    let (search, found) = measure(|| frames[0].count(&Query::new().word_ci(12, &vocabulary[0])).unwrap());
    search.print("search_pending", &format!("matches={found}"));
    let (commit, ()) = measure(|| store.commit().unwrap());
    commit.print("commit", &format!("disk_bytes={}", store.disk_bytes().unwrap()));
    let (again, matches) = measure(|| frames[0].count(&Query::new().word_ci(12, &vocabulary[0])).unwrap());
    again.print("search_committed", &format!("matches={matches}"));
}
