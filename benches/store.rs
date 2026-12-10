//! Benchmarks on synthetic logs (no corpus needed): tokenizing, inserting, committing, opening, hydrating rows,
//! searching and the ingest writer. Run with `cargo bench` (add `-- --quick` for a fast pass). For compression ratios
//! on real logs use the examples (`tune_corpus`, `search_corpus`).

use adaptif_gatotkaca_logsquash::{
    CacheOptions, Column, ColumnType, DataFrame, DefaultSplitter, IndexCache, IngestOptions, OrderBy, OwnedValue, Page, PendingMode, Query,
    Schema, Store, StoreLayout, StoreOptions, Tokenizer, TokenizerOptions, Value, Words,
};
use bytes::BytesMut;
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;
use std::path::Path;
use std::sync::OnceLock;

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

/// One synthetic log row: (level, message, JSON data, id, timestamp text).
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

fn fill(store: &Store, rows: u64) {
    let frame = store.create_frame("logs", schema()).unwrap();
    let mut rng = Rng(7);
    for i in 0..rows {
        let (level, msg, data, id, ts) = row(i, &mut rng);
        frame.push_row(&[Value::I64(id), Value::Str(&ts), Value::Str(&level), Value::Str(&msg), Value::Str(&data)]).unwrap();
        if i % 1000 == 999 {
            store.commit_if_full().unwrap();
        }
    }
    store.commit().unwrap();
}

fn options() -> StoreOptions {
    StoreOptions { zstd_level: 3, ..StoreOptions::default() }
}

/// A sealed store of `ROWS` rows written with `options`.
fn sealed(options: StoreOptions) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options).unwrap();
    fill(&store, ROWS);
    store.seal().unwrap();
    dir
}

/// A committed store of `ROWS` rows, built once and shared by the read benchmarks.
fn committed() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| sealed(options())).path()
}

/// As [`committed`], written without index files: every search scans.
fn unindexed() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| sealed(StoreOptions { indexing: false, ..options() })).path()
}

/// A sealed store of `ROWS` rows with a key in no order, to sort by: (key, level).
fn shuffled() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path(), options()).unwrap();
        let schema = Schema::new(vec![Column::new("key", ColumnType::I64), Column::new("level", ColumnType::String).index_equality()]);
        let frame = store.create_frame("logs", schema.unwrap()).unwrap();
        let mut rng = Rng(13);
        for _ in 0..ROWS {
            let level = LEVELS[rng.next() as usize % LEVELS.len()];
            frame.push_row(&[Value::I64(rng.next() as i64), Value::Str(level)]).unwrap();
        }
        store.seal().unwrap();
        dir
    })
    .path()
}

/// As [`committed`], in 10 segments of 10,000 rows.
fn segmented() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| sealed(StoreOptions { segment_rows: 10_000, ..options() })).path()
}

/// As [`segmented`], in a packed folder: the 10 segments in one file and their indexes in another.
fn segmented_packed() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| sealed(StoreOptions { segment_rows: 10_000, layout: StoreLayout::Packed, ..options() })).path()
}

/// As [`committed`], in a packed folder.
fn committed_packed() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| sealed(StoreOptions { layout: StoreLayout::Packed, ..options() })).path()
}

fn tokenizing(c: &mut Criterion) {
    let words = Words::new(64 << 20);
    let tokenizer = Tokenizer::new(words, TokenizerOptions::default());
    let mut rng = Rng(1);
    let lines: Vec<String> = (0..1000).map(|i| row(i, &mut rng).2).collect();
    let bytes: usize = lines.iter().map(String::len).sum();
    let mut group = c.benchmark_group("tokenizer");
    group.throughput(Throughput::Bytes(bytes as u64));
    let mut out = BytesMut::new();
    group.bench_function("encode 1000 JSON strings", |b| {
        b.iter(|| {
            for line in &lines {
                out.clear();
                tokenizer.encode(line, &DefaultSplitter, &mut out).unwrap();
            }
            black_box(out.len())
        })
    });
    group.finish();
}

fn inserting(c: &mut Criterion) {
    let mut rng = Rng(3);
    let rows: Vec<_> = (0..1000).map(|i| row(i, &mut rng)).collect();
    let mut group = c.benchmark_group("dataframe");
    group.throughput(Throughput::Elements(rows.len() as u64));
    group.bench_function("push_row x1000 (in memory)", |b| {
        b.iter_batched(
            || DataFrame::new(schema(), Words::new(64 << 20)),
            |frame| {
                for (level, msg, data, id, ts) in &rows {
                    frame.push_row(&[Value::I64(*id), Value::Str(ts), Value::Str(level), Value::Str(msg), Value::Str(data)]).unwrap();
                }
                frame
            },
            BatchSize::LargeInput,
        )
    });
    for (name, pending) in [
        ("push_row x1000 into a store (mapped pending buffer)", PendingMode::Mapped),
        ("push_row x1000 into a store (memory pending buffer)", PendingMode::Memory),
    ] {
        group.bench_function(name, |b| {
            b.iter_batched(
                || {
                    let dir = tempfile::tempdir().unwrap();
                    let store = Store::create(dir.path(), StoreOptions { pending, ..options() }).unwrap();
                    let frame = store.create_frame("logs", schema()).unwrap();
                    (dir, store, frame)
                },
                |(dir, store, frame)| {
                    for (level, msg, data, id, ts) in &rows {
                        frame.push_row(&[Value::I64(*id), Value::Str(ts), Value::Str(level), Value::Str(msg), Value::Str(data)]).unwrap();
                    }
                    (dir, store, frame)
                },
                BatchSize::PerIteration,
            )
        });
    }
    group.finish();
}

fn writing(c: &mut Criterion) {
    let mut group = c.benchmark_group("store");
    group.sample_size(10);
    let (files, packed) = (StoreLayout::Files, StoreLayout::Packed);
    for (name, level, layout) in [
        ("commit 20k rows with indexes (zstd 3)", 3, files),
        ("commit 20k rows with indexes (zstd 19)", 19, files),
        ("commit 20k rows with indexes (zstd 3) (packed)", 3, packed),
    ] {
        group.bench_function(name, |b| {
            b.iter_batched(
                || {
                    let dir = tempfile::tempdir().unwrap();
                    let store = Store::create(dir.path(), StoreOptions { zstd_level: level, layout, ..options() }).unwrap();
                    let frame = store.create_frame("logs", schema()).unwrap();
                    let mut rng = Rng(5);
                    for i in 0..20_000 {
                        let (level, msg, data, id, ts) = row(i, &mut rng);
                        frame
                            .push_row(&[Value::I64(id), Value::Str(&ts), Value::Str(&level), Value::Str(&msg), Value::Str(&data)])
                            .unwrap();
                    }
                    (dir, store)
                },
                |(dir, store)| {
                    store.commit().unwrap();
                    (dir, store)
                },
                BatchSize::PerIteration,
            )
        });
    }
    group.bench_function("build_indexes (4 segments)", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir().unwrap();
                let opts = StoreOptions { indexing: false, segment_rows: 5000, ..options() };
                let store = Store::create(dir.path(), opts).unwrap();
                fill(&store, 20_000);
                store.seal().unwrap();
                dir
            },
            |dir| {
                black_box(Store::build_indexes(dir.path(), options()).unwrap());
                dir
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
}

fn reading(c: &mut Criterion) {
    let dir = committed();
    let mut group = c.benchmark_group("read");
    group.bench_function("open_read_only (100k rows)", |b| b.iter(|| black_box(Store::open_read_only(dir, options()).unwrap())));

    let store = Store::open_read_only(dir, options()).unwrap();
    let frame = store.frame("logs").unwrap();
    let mut rng = Rng(11);
    group.bench_function("hydrate one random row", |b| b.iter(|| black_box(frame.row(rng.next() % ROWS).unwrap())));
    group.throughput(Throughput::Elements(100));
    group.bench_function("hydrate 100 consecutive rows", |b| {
        b.iter(|| {
            let start = rng.next() % (ROWS - 100);
            for row in start..start + 100 {
                black_box(frame.row(row).unwrap());
            }
        })
    });
    group.throughput(Throughput::Elements(10_000));
    group.bench_function("iterate 10,000 rows", |b| b.iter(|| frame.rows().take(10_000).for_each(|row| _ = black_box(row.unwrap()))));
    group.finish();

    let mut group = c.benchmark_group("read");
    let uncached = Store::open_read_only(dir, StoreOptions { cache_bytes: 0, ..options() }).unwrap();
    let uncached_frame = uncached.frame("logs").unwrap();
    group
        .bench_function("hydrate one random row (cache_bytes 0)", |b| b.iter(|| black_box(uncached_frame.row(rng.next() % ROWS).unwrap())));
    group.bench_function("open_read_only (10 segments)", |b| b.iter(|| black_box(Store::open_read_only(segmented(), options()).unwrap())));
    let on_demand = StoreOptions { cache: CacheOptions { indexes: IndexCache::OnDemand, ..CacheOptions::default() }, ..options() };
    group.bench_function("open_read_only (10 segments, indexes on demand)", |b| {
        b.iter(|| black_box(Store::open_read_only(segmented(), on_demand.clone()).unwrap()))
    });
    let packed = segmented_packed();
    group.bench_function("open_read_only (10 segments) (packed)", |b| {
        b.iter(|| black_box(Store::open_read_only(packed, options()).unwrap()))
    });
    let packed = Store::open_read_only(committed_packed(), options()).unwrap();
    let packed_frame = packed.frame("logs").unwrap();
    group.bench_function("hydrate one random row (packed)", |b| b.iter(|| black_box(packed_frame.row(rng.next() % ROWS).unwrap())));
    group.finish();

    let mut group = c.benchmark_group("search");
    let queries: Vec<(&str, Query)> = vec![
        ("word 'rejected' in msg", Query::new().word(3, "rejected")),
        ("word, case-insensitive", Query::new().word_ci(3, "REJECTED")),
        ("phrase 'in 5'", Query::new().phrase(3, "attempt 3")),
        ("equals level = ERROR", Query::new().equals(2, Value::Str("ERROR"))),
        (
            "word + equals + range",
            Query::new().word(3, "queued").equals(2, Value::Str("WARN")).range(0, Some(Value::I64(20_000)), Some(Value::I64(60_000))),
        ),
        (
            "time range (text bounds)",
            Query::new().range(1, Some(Value::Str("2026-11-18T05:00:00Z")), Some(Value::Str("2026-11-18T06:00:00Z"))),
        ),
        ("word in JSON 'line'", Query::new().word(4, "line")),
        ("single char scan ':'", Query::new().word(3, ":")),
    ];
    for (name, query) in &queries {
        group.bench_function(*name, |b| b.iter(|| black_box(frame.count(query).unwrap())));
    }
    let page = Page { order_by: Some(OrderBy { column: 0, descending: true }), offset: 0, limit: 50 };
    let errors = Query::new().equals(2, Value::Str("ERROR"));
    group.bench_function("page of 50, sorted by id", |b| b.iter(|| black_box(frame.search_page(&errors, &page).unwrap())));
    group.bench_function("prefix suggestions 'rej'", |b| b.iter(|| black_box(store.words_with_prefix("rej", 10))));
    group.bench_function("lookup_word (sealed)", |b| b.iter(|| black_box(store.lookup_word(black_box("rejected")))));
    let unordered = Store::open_read_only(shuffled(), options()).unwrap();
    let unordered_frame = unordered.frame("logs").unwrap();
    group.bench_function("page of 50, sorted by a key in no order", |b| {
        b.iter(|| black_box(unordered_frame.search_page(&Query::new().equals(1, Value::Str("ERROR")), &page).unwrap()))
    });
    let day = |query: Query| query.range(1, Some(Value::Str("2026-11-18T00:00:00Z")), Some(Value::Str("2026-11-18T23:59:59Z")));
    let whole_day = day(Query::new().word(3, "user7"));
    group.bench_function("word 'user7' + whole-day range", |b| b.iter(|| black_box(frame.count(&whole_day).unwrap())));
    let segments = Store::open_read_only(segmented(), options()).unwrap();
    let segments_frame = segments.frame("logs").unwrap();
    let hour =
        Query::new().word(3, "rejected").range(1, Some(Value::Str("2026-11-18T05:00:00Z")), Some(Value::Str("2026-11-18T06:00:00Z")));
    group.bench_function("word + one hour (10 segments)", |b| b.iter(|| black_box(segments_frame.count(&hour).unwrap())));
    group.finish();

    // the same store without index files: every filter is checked row by row
    let scanned = Store::open_read_only(unindexed(), options()).unwrap();
    let scanned_frame = scanned.frame("logs").unwrap();
    let mut group = c.benchmark_group("scan");
    let scans: Vec<(&str, Query)> = vec![
        ("word 'rejected' (no index)", Query::new().word(3, "rejected")),
        ("word, case-insensitive (no index)", Query::new().word_ci(3, "REJECTED")),
        ("equals level = ERROR (no index)", Query::new().equals(2, Value::Str("ERROR"))),
    ];
    for (name, query) in &scans {
        group.bench_function(*name, |b| b.iter(|| black_box(scanned_frame.count(query).unwrap())));
    }
    group.finish();
}

fn ingesting(c: &mut Criterion) {
    const SENDERS: u64 = 4;
    const PER_SENDER: u64 = 25_000;
    let mut rng = Rng(13);
    let lanes: Vec<Vec<Vec<OwnedValue>>> = (0..SENDERS)
        .map(|sender| {
            (0..PER_SENDER)
                .map(|n| {
                    let (level, msg, data, id, ts) = row(sender * PER_SENDER + n, &mut rng);
                    vec![OwnedValue::I64(id), OwnedValue::Str(ts), OwnedValue::Str(level), OwnedValue::Str(msg), OwnedValue::Str(data)]
                })
                .collect()
        })
        .collect();
    let mut group = c.benchmark_group("ingest");
    group.sample_size(10);
    group.throughput(Throughput::Elements(SENDERS * PER_SENDER));
    group.bench_function("4 senders x 25,000 rows, then close", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir().unwrap();
                let store = Store::create(dir.path(), StoreOptions { pending: PendingMode::Memory, ..options() }).unwrap();
                let frame = store.create_frame("logs", schema()).unwrap();
                (dir, store, frame, lanes.clone())
            },
            |(dir, store, frame, lanes)| {
                let writer = frame.ingest(IngestOptions::default()).unwrap();
                let producers: Vec<_> = lanes
                    .into_iter()
                    .map(|rows| {
                        let mut sender = writer.sender().unwrap();
                        std::thread::spawn(move || {
                            for row in rows {
                                sender.send(row).unwrap();
                            }
                        })
                    })
                    .collect();
                for producer in producers {
                    producer.join().unwrap();
                }
                assert_eq!(writer.close().unwrap(), SENDERS * PER_SENDER);
                (dir, store, frame)
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
}

criterion_group!(benches, tokenizing, inserting, writing, reading, ingesting);
criterion_main!(benches);
