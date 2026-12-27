// Writes a folder from a fixed generator and checks one, so that two versions of the crate can read and continue each
// other's folders (DESIGN.md decision 219; `just compat-09` runs the crossings, `scripts/compat.sh`).
//
// This file is also the whole program of `compat/v09`, which `include!`s it to build it against 0.9.0 from crates.io.
// So it is one file, it has no inner attribute and no inner doc comment, and it uses only `std` and the public API that
// 0.9.0 already had: options are built with `..StoreOptions::default()`.
//
//     compat_folder write <dir> <files|packed> <sealed|open>
//     compat_folder check <dir> <rows>
//     compat_folder resume <dir>
//     compat_folder inspect <dir>
//     compat_folder rows
//
// Exit 0: done, one line on stdout. Exit 1: one line on stderr that names the first difference. Exit 2: usage.

use std::path::Path;
use std::process::ExitCode;

use adaptif_gatotkaca_logsquash::{Column, ColumnType, Frame, OwnedValue, Query, Schema, Store, StoreLayout, StoreOptions, Value};

// Rows of the first frame that `write` commits; the second frame has a tenth of them.
const ROWS: u64 = 60_000;
// Rows of the first frame that `write <dir> <layout> open` leaves pending.
const PENDING: u64 = 1_000;
// Rows of the first frame that `resume` adds and commits.
const RESUMED: u64 = 1_000;
const LEVEL: i32 = 19;
const SEED: u64 = 0x6c6f_6773_7175_6173;
// Distinct words the text column draws from. The index of each committed segment has to be over `INDEX_BYTES` on disk.
const VOCABULARY: u64 = 300_000;
const INDEX_BYTES: u64 = 1 << 20;

const LOGS: &str = "logs";
const METRICS: &str = "metrics";

// Columns of `logs` that the queries name.
const STATUS: usize = 1;
const MESSAGE: usize = 2;
const TRACE: usize = 3;
// Columns of `metrics` that the queries name.
const HOST: usize = 1;
const BODY: usize = 9;

const COMMON: [&str; 10] = ["request", "timeout", "connection", "refused", "upstream", "retry", "worker", "queue", "failed", "accepted"];

const USAGE: &str = "usage: compat_folder write <dir> <files|packed> <sealed|open>
       compat_folder check <dir> <rows>
       compat_folder resume <dir>
       compat_folder inspect <dir>
       compat_folder rows";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args.as_slice() {
        ["write", dir, layout @ ("files" | "packed"), state @ ("sealed" | "open")] => {
            let layout = if *layout == "packed" { StoreLayout::Packed } else { StoreLayout::Files };
            write(Path::new(dir), layout, *state == "sealed").map(|rows| format!("write {dir}: {rows}"))
        }
        ["check", dir, rows] => match rows.parse() {
            Ok(rows) => check(Path::new(dir), rows).map(|rows| format!("check {dir}: {rows}")),
            Err(_) => return usage(),
        },
        ["resume", dir] => resume(Path::new(dir)).map(|rows| format!("resume {dir}: {rows}")),
        ["inspect", dir] => inspect(Path::new(dir)).map(|rows| format!("inspect {dir}: {rows}")),
        ["rows"] => Ok(format!("{ROWS} {PENDING} {RESUMED}")),
        _ => return usage(),
    };
    match done {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("{}", failure.replace('\n', " "));
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn failed<E: std::fmt::Debug>(what: &str) -> impl FnOnce(E) -> String {
    move |error| format!("{what}: {error:?}")
}

// The generator: everything below is a pure function of the frame and the row number.

struct Random(u64);

impl Random {
    fn new(frame: u64, row: u64) -> Self {
        let mut random = Random(SEED ^ (frame << 56) ^ row);
        random.0 = random.next();
        random
    }

    // splitmix64
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

// Word number `number` of the vocabulary: three syllables, so that no two numbers give the same word.
fn vocabulary_word(mut number: u64) -> String {
    const CONSONANTS: &[u8] = b"bcdfghjklmnpqrstvwxyz";
    const VOWELS: &[u8] = b"aeiou";
    let mut word = String::new();
    for _ in 0..3 {
        word.push(char::from(CONSONANTS[(number % 21) as usize]));
        number /= 21;
        word.push(char::from(VOWELS[(number % 5) as usize]));
        number /= 5;
    }
    word
}

fn some_case(word: &str, random: &mut Random) -> String {
    match random.below(8) {
        0 => word.to_ascii_uppercase(),
        1 => word[..1].to_ascii_uppercase() + &word[1..],
        _ => word.to_owned(),
    }
}

fn uuid(random: &mut Random) -> String {
    let (a, b) = (random.next(), random.next());
    format!("{:08x}-{:04x}-{:04x}-{:04x}-{:012x}", a >> 32, (a >> 16) & 0xffff, a & 0xffff, b >> 48, b & 0xffff_ffff_ffff)
}

fn hex(random: &mut Random) -> String {
    format!("{:016x}{:016x}", random.next(), random.next())
}

fn message(row: u64, random: &mut Random) -> String {
    // whole strings that many rows share
    if row % 16 == 3 {
        return format!("connection refused by Upstream node {}, retry", row % 40);
    }
    let mut text = String::new();
    for at in 0..12 {
        if at > 0 {
            text.push_str(match random.below(12) {
                0 => ", ",
                1 => ": ",
                2 => "=",
                _ => " ",
            });
        }
        let word = if random.below(4) == 0 {
            some_case(COMMON[random.below(COMMON.len() as u64) as usize], random)
        } else {
            some_case(&vocabulary_word(random.below(VOCABULARY)), random)
        };
        text.push_str(&word);
    }
    if row % 11 == 5 {
        text.push_str(" connection refused");
    }
    if row.is_multiple_of(7) {
        text.push_str(&format!(" id={}", uuid(random)));
    }
    if row.is_multiple_of(13) {
        text.push_str(&format!(" hash {}", hex(random)));
    }
    text
}

fn log_schema() -> Result<Schema, String> {
    Schema::new(vec![
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("status", ColumnType::U32),
        Column::new("message", ColumnType::String).index_words().case_insensitive(),
        Column::new("trace", ColumnType::String).index_equality(),
        Column::new("note", ColumnType::String),
    ])
    .map_err(failed("schema of logs"))
}

fn log_row(row: u64) -> Vec<OwnedValue> {
    let mut random = Random::new(1, row);
    let status = [200, 201, 204, 301, 404, 500, 503][random.below(7) as usize];
    let text = message(row, &mut random);
    let trace = match row % 10 {
        0 => format!("shared-session-{}", row % 200 / 10),
        1 => hex(&mut random),
        _ => uuid(&mut random),
    };
    let note = match row % 5 {
        0 => OwnedValue::Null,
        1 => OwnedValue::Str("Served from cache".to_owned()),
        _ => OwnedValue::Str(format!("attempt {} of 5", row % 5)),
    };
    vec![
        OwnedValue::TimestampMs(1_760_000_000_000 + row as i64 * 7),
        OwnedValue::U32(status),
        OwnedValue::Str(text),
        OwnedValue::Str(trace),
        note,
    ]
}

fn metric_schema() -> Result<Schema, String> {
    Schema::new(vec![
        Column::new("ts", ColumnType::TimestampSec),
        Column::new("host", ColumnType::String).index_equality(),
        Column::new("delta", ColumnType::I64),
        Column::new("ratio", ColumnType::F64),
        Column::new("ok", ColumnType::Bool),
        Column::new("grade", ColumnType::Char),
        Column::new("day", ColumnType::Date),
        Column::new("at", ColumnType::TimestampTz),
        Column::new("payload", ColumnType::Blob),
        Column::new("body", ColumnType::String).json_escapes().index_words(),
    ])
    .map_err(failed("schema of metrics"))
}

fn metric_row(row: u64) -> Vec<OwnedValue> {
    let mut random = Random::new(2, row);
    let payload = if row.is_multiple_of(4) {
        OwnedValue::Null
    } else {
        OwnedValue::Blob((0..random.below(48)).map(|_| random.next() as u8).collect())
    };
    vec![
        OwnedValue::TimestampSec(1_760_000_000 + row as i64),
        OwnedValue::Str(format!("node-{}.internal", random.below(12))),
        OwnedValue::I64(random.next() as i64 >> 20),
        OwnedValue::F64(random.below(1_000_000) as f64 / 997.0),
        OwnedValue::Bool(random.below(2) == 0),
        OwnedValue::Char(['a', 'b', 'é', '✓'][random.below(4) as usize]),
        OwnedValue::Date(20_000 + (row / 500) as i32),
        OwnedValue::TimestampTz { millis: 1_760_000_000_000 + row as i64 * 1_000, offset_minutes: 420 },
        payload,
        OwnedValue::Str(format!(r#"{{"level":"warn","line":"disk {}\nfull on {}"}}"#, row % 9, vocabulary_word(random.below(500)))),
    ]
}

fn borrowed(value: &OwnedValue) -> Value<'_> {
    match value {
        OwnedValue::Null => Value::Null,
        OwnedValue::I8(v) => Value::I8(*v),
        OwnedValue::I16(v) => Value::I16(*v),
        OwnedValue::I32(v) => Value::I32(*v),
        OwnedValue::I64(v) => Value::I64(*v),
        OwnedValue::U8(v) => Value::U8(*v),
        OwnedValue::U16(v) => Value::U16(*v),
        OwnedValue::U32(v) => Value::U32(*v),
        OwnedValue::U64(v) => Value::U64(*v),
        OwnedValue::F32(v) => Value::F32(*v),
        OwnedValue::F64(v) => Value::F64(*v),
        OwnedValue::Bool(v) => Value::Bool(*v),
        OwnedValue::Char(v) => Value::Char(*v),
        OwnedValue::TimestampSec(v) => Value::TimestampSec(*v),
        OwnedValue::TimestampMs(v) => Value::TimestampMs(*v),
        OwnedValue::TimestampUs(v) => Value::TimestampUs(*v),
        OwnedValue::TimestampNs(v) => Value::TimestampNs(*v),
        OwnedValue::Date(v) => Value::Date(*v),
        OwnedValue::TimeOfDay(v) => Value::TimeOfDay(*v),
        OwnedValue::TimestampTz { millis, offset_minutes } => Value::TimestampTz { millis: *millis, offset_minutes: *offset_minutes },
        OwnedValue::Str(v) => Value::Str(v),
        OwnedValue::Blob(v) => Value::Blob(v),
    }
}

// The queries, and the plain filter that says which generated rows each must find. The generated text is ASCII in the
// columns that are searched by word. The plain filter does not know JSON escapes, so a word queried in `body` is one
// that stands next to no escape.

enum Filter {
    Word(usize, &'static str),
    WordCi(usize, &'static str),
    Phrase(usize, &'static str),
    Equals(usize, OwnedValue),
    Range(usize, u32, u32),
    // matches no row
    Absent(usize, &'static str),
}

// A text as search sees it: each run of letters and digits, and every other character on its own.
fn symbols(text: &str) -> Vec<&str> {
    let mut symbols = Vec::new();
    let mut word_from = None;
    for (at, c) in text.char_indices() {
        if c.is_alphanumeric() {
            word_from.get_or_insert(at);
        } else {
            if let Some(from) = word_from.take() {
                symbols.push(&text[from..at]);
            }
            symbols.push(&text[at..at + c.len_utf8()]);
        }
    }
    if let Some(from) = word_from {
        symbols.push(&text[from..]);
    }
    symbols
}

impl Filter {
    fn query(&self) -> Query {
        let query = Query::new();
        match self {
            Filter::Word(column, word) | Filter::Absent(column, word) => query.word(*column, word),
            Filter::WordCi(column, word) => query.word_ci(*column, word),
            Filter::Phrase(column, text) => query.phrase(*column, text),
            Filter::Equals(column, value) => query.equals(*column, borrowed(value)),
            Filter::Range(column, min, max) => query.range(*column, Some(Value::U32(*min)), Some(Value::U32(*max))),
        }
    }

    fn matches(&self, row: &[OwnedValue]) -> bool {
        let text = |column: usize| match &row[column] {
            OwnedValue::Str(text) => symbols(text),
            _ => Vec::new(),
        };
        match self {
            Filter::Word(column, word) | Filter::Absent(column, word) => text(*column).contains(word),
            Filter::WordCi(column, word) => text(*column).iter().any(|s| s.eq_ignore_ascii_case(word)),
            Filter::Phrase(column, phrase) => {
                let phrase = symbols(phrase);
                text(*column).windows(phrase.len()).any(|w| w == phrase.as_slice())
            }
            Filter::Equals(column, value) => row[*column] == *value,
            Filter::Range(column, min, max) => matches!(&row[*column], OwnedValue::U32(v) if v >= min && v <= max),
        }
    }

    fn name(&self) -> String {
        match self {
            Filter::Word(column, word) => format!("word({column}, {word:?})"),
            Filter::WordCi(column, word) => format!("word_ci({column}, {word:?})"),
            Filter::Phrase(column, text) => format!("phrase({column}, {text:?})"),
            Filter::Equals(column, value) => format!("equals({column}, {value:?})"),
            Filter::Range(column, min, max) => format!("range({column}, {min}, {max})"),
            Filter::Absent(column, word) => format!("word({column}, {word:?}) that matches nothing"),
        }
    }
}

fn log_filters(rows: u64) -> Vec<Filter> {
    let mut filters = vec![
        Filter::Word(MESSAGE, "timeout"),
        Filter::Phrase(MESSAGE, "connection refused"),
        Filter::WordCi(MESSAGE, "upstream"),
        Filter::Equals(TRACE, OwnedValue::Str("shared-session-3".to_owned())),
        Filter::Equals(STATUS, OwnedValue::U32(503)),
        Filter::Range(STATUS, 200, 299),
        Filter::Absent(MESSAGE, "nosuchword"),
    ];
    // one row by its own id in each part of the folder: committed, pending at `write`, added by `resume`
    for row in [2, ROWS - 2, ROWS + 2, ROWS + PENDING + 2] {
        if row < rows {
            filters.push(Filter::Equals(TRACE, log_row(row)[TRACE].clone()));
        }
    }
    filters
}

fn metric_filters() -> Vec<Filter> {
    // "jababa" is `vocabulary_word(7)`, one of the words the lines of `body` end in
    vec![Filter::Equals(HOST, OwnedValue::Str("node-7.internal".to_owned())), Filter::Word(BODY, "jababa")]
}

fn options(layout: StoreLayout) -> StoreOptions {
    StoreOptions { zstd_level: LEVEL, layout, ..StoreOptions::default() }
}

fn push(frame: &Frame, rows: std::ops::Range<u64>, generate: fn(u64) -> Vec<OwnedValue>) -> Result<(), String> {
    for row in rows {
        let values = generate(row);
        let values: Vec<Value<'_>> = values.iter().map(borrowed).collect();
        let at = frame.push_row(&values).map_err(failed("push_row"))?;
        if at != row {
            return Err(format!("frame {} row {row}: push_row stored it as row {at}", frame.name()));
        }
    }
    Ok(())
}

// "logs=60000 metrics=6000"
fn lengths(store: &Store) -> Result<String, String> {
    let mut lengths = Vec::new();
    for name in store.frame_names().map_err(failed("frame_names"))? {
        let frame = store.frame(&name).map_err(failed("frame"))?;
        lengths.push(format!("{name}={}", frame.len().map_err(failed("len"))?));
    }
    Ok(lengths.join(" "))
}

fn write(dir: &Path, layout: StoreLayout, sealed: bool) -> Result<String, String> {
    if dir.exists() {
        return Err(format!("write {}: the folder exists", dir.display()));
    }
    let store = Store::create(dir, options(layout)).map_err(failed("create"))?;
    let logs = store.create_frame(LOGS, log_schema()?).map_err(failed("create_frame"))?;
    let metrics = store.create_frame(METRICS, metric_schema()?).map_err(failed("create_frame"))?;
    // two segments for each frame
    push(&logs, 0..ROWS / 2, log_row)?;
    push(&metrics, 0..ROWS / 20, metric_row)?;
    store.commit().map_err(failed("commit"))?;
    push(&logs, ROWS / 2..ROWS, log_row)?;
    push(&metrics, ROWS / 20..ROWS / 10, metric_row)?;
    store.commit().map_err(failed("commit"))?;
    if sealed {
        store.seal().map_err(failed("seal"))?;
    } else {
        // no commit: these stay in the pending files for the next open
        push(&logs, ROWS..ROWS + PENDING, log_row)?;
    }
    let rows = lengths(&store)?;
    drop((logs, metrics, store));
    require_large_index(dir, layout)?;
    Ok(rows)
}

// An index over 1 MiB on disk was over 1 MiB before it was compressed, which is when 0.10.0 compresses it differently.
fn require_large_index(dir: &Path, layout: StoreLayout) -> Result<(), String> {
    let mut largest = 0;
    for entry in std::fs::read_dir(dir).map_err(failed("read_dir"))? {
        let entry = entry.map_err(failed("read_dir"))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `words.idx` is the word table of a sealed folder, not the index of a segment
        let index = match layout {
            StoreLayout::Packed => name == "indexes.bin",
            _ => name.ends_with(".idx") && name != "words.idx",
        };
        if index {
            largest = largest.max(entry.metadata().map_err(failed("metadata"))?.len());
        }
    }
    if largest <= INDEX_BYTES {
        return Err(format!("write {}: the largest index file has {largest} bytes, expected over {INDEX_BYTES}", dir.display()));
    }
    Ok(())
}

// Equal values; floats by their bits.
fn same(a: &OwnedValue, b: &OwnedValue) -> bool {
    match (a, b) {
        (OwnedValue::F32(a), OwnedValue::F32(b)) => a.to_bits() == b.to_bits(),
        (OwnedValue::F64(a), OwnedValue::F64(b)) => a.to_bits() == b.to_bits(),
        _ => a == b,
    }
}

fn check_frame(store: &Store, name: &str, rows: u64, generate: fn(u64) -> Vec<OwnedValue>, filters: &[Filter]) -> Result<(), String> {
    let frame = store.frame(name).map_err(failed(&format!("frame {name}")))?;
    let found = frame.len().map_err(failed("len"))?;
    if found != rows {
        return Err(format!("frame {name}: expected {rows} rows, found {found}"));
    }
    let mut expected_matches: Vec<Vec<u64>> = filters.iter().map(|_| Vec::new()).collect();
    let mut read = frame.rows();
    for row in 0..rows {
        let expected = generate(row);
        let found = match read.next() {
            Some(found) => found.map_err(failed(&format!("frame {name} row {row}")))?,
            None => return Err(format!("frame {name}: expected {rows} rows, read {row}")),
        };
        if found.len() != expected.len() {
            return Err(format!("frame {name} row {row}: expected {} columns, found {}", expected.len(), found.len()));
        }
        for (column, (expected, found)) in expected.iter().zip(&found).enumerate() {
            if !same(expected, found) {
                return Err(format!("frame {name} row {row} column {column}: expected {expected:?}, found {found:?}"));
            }
        }
        for (filter, matches) in filters.iter().zip(&mut expected_matches) {
            if filter.matches(&expected) {
                matches.push(row);
            }
        }
    }
    if read.next().is_some() {
        return Err(format!("frame {name}: expected {rows} rows, read more"));
    }
    for (filter, expected) in filters.iter().zip(&expected_matches) {
        let what = format!("frame {name} query {}", filter.name());
        // a query that finds nothing by mistake would check nothing
        if expected.is_empty() != matches!(filter, Filter::Absent(..)) {
            return Err(format!("{what}: the generator has {} matching rows", expected.len()));
        }
        let query = filter.query();
        let mut found = Vec::new();
        for row in frame.search(&query).map_err(failed(&what))? {
            found.push(row.map_err(failed(&what))?);
        }
        if let Some(at) = (0..expected.len().max(found.len())).find(|&at| expected.get(at) != found.get(at)) {
            return Err(format!(
                "{what}: expected {} rows, found {}; match {at}: expected row {:?}, found {:?}",
                expected.len(),
                found.len(),
                expected.get(at),
                found.get(at)
            ));
        }
    }
    Ok(())
}

fn check(dir: &Path, rows: u64) -> Result<String, String> {
    let store = Store::open_read_only(dir, StoreOptions::default()).map_err(failed("open_read_only"))?;
    store.verify().map_err(failed("verify"))?;
    let mut names = store.frame_names().map_err(failed("frame_names"))?;
    names.sort();
    if names != [LOGS, METRICS] {
        return Err(format!("frames: expected {:?}, found {names:?}", [LOGS, METRICS]));
    }
    check_frame(&store, LOGS, rows, log_row, &log_filters(rows))?;
    check_frame(&store, METRICS, ROWS / 10, metric_row, &metric_filters())?;
    lengths(&store)
}

fn resume(dir: &Path) -> Result<String, String> {
    let store = Store::open(dir, StoreOptions { zstd_level: LEVEL, ..StoreOptions::default() }).map_err(failed("open"))?;
    let logs = store.frame(LOGS).map_err(failed("frame logs"))?;
    let found = logs.len().map_err(failed("len"))?;
    if found != ROWS + PENDING {
        return Err(format!("frame {LOGS}: expected {} rows with the pending ones, found {found}", ROWS + PENDING));
    }
    push(&logs, ROWS + PENDING..ROWS + PENDING + RESUMED, log_row)?;
    store.commit().map_err(failed("commit"))?;
    lengths(&store)
}

// For any folder: it says nothing about the content, only that every row can be read.
fn inspect(dir: &Path) -> Result<String, String> {
    let store = Store::open_read_only(dir, StoreOptions::default()).map_err(failed("open_read_only"))?;
    store.verify().map_err(failed("verify"))?;
    for name in store.frame_names().map_err(failed("frame_names"))? {
        let frame = store.frame(&name).map_err(failed(&format!("frame {name}")))?;
        let rows = frame.len().map_err(failed("len"))?;
        let mut read = 0;
        for row in frame.rows() {
            row.map_err(failed(&format!("frame {name} row {read}")))?;
            read += 1;
        }
        if read != rows {
            return Err(format!("frame {name}: expected {rows} rows, read {read}"));
        }
    }
    lengths(&store)
}
