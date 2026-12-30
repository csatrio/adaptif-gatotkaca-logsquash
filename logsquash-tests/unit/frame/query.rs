use super::*;

#[test]
fn intersection() {
    assert_eq!(intersect(&[1, 3, 5, 7], &[3, 4, 5, 8]), [3, 5]);
    assert!(intersect(&[], &[1]).is_empty());
}

use crate::dataframe::DataFrame;
use crate::schema::Column;
use std::cell::Cell;

fn frame(rows: u64) -> (DataFrame, std::sync::Arc<Words>) {
    let schema = Schema::new(vec![
        Column::new("id", ColumnType::U64),
        Column::new("level", ColumnType::String),
        Column::new("msg", ColumnType::String),
    ])
    .unwrap();
    let words = Words::new(1 << 24);
    let frame = DataFrame::new(schema, words.clone());
    for id in 0..rows {
        // levels repeat (one entry each, by dedup); messages are distinct except every 10th, which is fixed
        let level = ["INFO", "warn", "Error"][(id % 3) as usize];
        let msg = match id {
            _ if id % 10 == 0 => "disk is full: retry later".to_owned(),
            _ if id % 100 == 3 => format!("request {id} had a timeout after {} ms", id % 97),
            _ => format!("request {id} took {} ms: ok", id % 97),
        };
        let level = if id % 50 == 7 { Value::Null } else { Value::Str(level) };
        frame.push_row(&[Value::U64(id), level, Value::Str(&msg)]).unwrap();
    }
    (frame, words)
}

/// The rows of `frame` for which `keep` holds of the decoded row.
fn filtered(frame: &DataFrame, keep: impl Fn(&[OwnedValue]) -> bool) -> Vec<u32> {
    (0..frame.len()).filter(|&row| keep(&frame.row(row).unwrap())).map(|row| row as u32).collect()
}

fn text(value: &OwnedValue) -> Option<&str> {
    if let OwnedValue::Str(text) = value { Some(text) } else { None }
}

#[test]
fn scans_agree_with_a_filter_over_the_decoded_rows() {
    // more rows than the trial of a memo, so that both a memo that stays and one that gives up are used
    let (frame, words) = frame(u64::from(VERDICT_TRIAL) * 2 + 500);
    fn has_word(value: &OwnedValue, word: &str) -> bool {
        text(value).is_some_and(|t| t.split(|c: char| !c.is_alphanumeric()).any(|w| w == word))
    }
    fn has_word_ci(value: &OwnedValue, word: &str) -> bool {
        text(value).is_some_and(|t| t.split(|c: char| !c.is_alphanumeric()).any(|w| w.to_lowercase() == word.to_lowercase()))
    }
    type Check = fn(&[OwnedValue]) -> bool;
    let cases: Vec<(Query, Check)> = vec![
        (Query::new().equals(1, Value::Str("warn")), |r| text(&r[1]) == Some("warn")),
        (Query::new().equals(1, Value::Str("WARN")), |_| false),
        (Query::new().equals(1, Value::Null), |r| r[1] == OwnedValue::Null),
        (Query::new().word(1, "Error"), |r| has_word(&r[1], "Error")),
        (Query::new().word_ci(1, "ERROR"), |r| has_word_ci(&r[1], "error")),
        (Query::new().word_ci(2, "DISK"), |r| has_word_ci(&r[2], "disk")),
        (Query::new().word(2, "retry"), |r| has_word(&r[2], "retry")),
        (Query::new().word(2, ":"), |r| text(&r[2]).is_some_and(|t| t.contains(':'))),
        (Query::new().word_ci(2, "7"), |r| has_word(&r[2], "7")),
        (Query::new().phrase(2, "is full"), |r| text(&r[2]).is_some_and(|t| t.contains("is full"))),
        (Query::new().phrase(2, "took 5 ms"), |r| text(&r[2]).is_some_and(|t| t.contains("took 5 ms"))),
        (Query::new().equals(1, Value::Str("INFO")).word(2, "retry").range(0, Some(Value::U64(100)), Some(Value::U64(5000))), |r| {
            text(&r[1]) == Some("INFO") && has_word(&r[2], "retry") && matches!(r[0], OwnedValue::U64(100..=5000))
        }),
    ];
    for (query, keep) in &cases {
        let prepared = prepare(query, frame.schema(), &words, &TokenizerOptions::default()).unwrap();
        let found = frame.with_inner(|inner| evaluate(&BufferSource::all(inner), None, &words, &prepared, TextMatch::default())).unwrap();
        assert_eq!(found, filtered(&frame, keep), "{query:?}");
    }
}

#[test]
fn a_memo_keeps_repeated_cells_and_gives_up_on_distinct_ones() {
    let mut repeated = Verdicts::default();
    for round in 0..u64::from(VERDICT_TRIAL) * 2 {
        let cell = round % 3 + 1;
        match repeated.get(cell) {
            Some(known) => assert_eq!(known, cell == 2),
            None => repeated.remember(cell, cell == 2),
        }
    }
    assert!(!repeated.off && repeated.known.len() == 3);

    let mut distinct = Verdicts::default();
    for cell in 1..=u64::from(VERDICT_TRIAL) {
        assert_eq!(distinct.get(cell), None);
        distinct.remember(cell, true);
    }
    assert!(distinct.off && distinct.known.is_empty(), "no hit in the trial: the memo is off and holds nothing");
    distinct.remember(1, true);
    assert!(distinct.known.is_empty(), "a memo that is off takes nothing");

    let mut full = Verdicts::default();
    // cells that repeat often enough to pass the trial, and more distinct ones than the memo takes
    for cell in (0..VERDICT_ENTRIES as u64 * 2).flat_map(|cell| [cell, cell]) {
        if full.get(cell).is_none() {
            full.remember(cell, false);
        }
    }
    assert!(!full.off && full.known.len() == VERDICT_ENTRIES);
}

/// A source that does not have the entry of a cell the first time it is asked for it, as the segment of an
/// asynchronous store whose row-heap block is not loaded.
struct Skipping<'a> {
    rows: BufferSource<'a>,
    skipped: Cell<u64>,
    seen: std::cell::RefCell<std::collections::HashSet<u64>>,
}

impl RowSource for Skipping<'_> {
    fn row_count(&self) -> u64 {
        self.rows.row_count()
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        self.rows.cell(row, column)
    }

    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if self.seen.borrow_mut().insert(cell) {
            self.skipped.set(self.skipped.get() + 1);
            return Ok(());
        }
        self.rows.with_entry(cell, f)
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        self.rows.range(column, lo, hi)
    }

    fn skipped(&self) -> u64 {
        self.skipped.get()
    }
}

#[test]
fn a_verdict_is_not_remembered_for_a_skipped_entry() {
    let (frame, words) = frame(60);
    let prepared = prepare(&Query::new().equals(1, Value::Str("warn")), frame.schema(), &words, &TokenizerOptions::default()).unwrap();
    frame
        .with_inner(|inner| {
            let source = Skipping { rows: BufferSource::all(inner), skipped: Cell::new(0), seen: Default::default() };
            // the first row of each level is skipped and kept as "not decided"; the later ones are decided by their entry
            let found = evaluate(&source, None, &words, &prepared, TextMatch::default())?;
            let expected: Vec<u32> = (0..60).filter(|id| id % 3 == 1 || [0, 2].contains(id)).filter(|id| id % 50 != 7).collect();
            assert_eq!(found, expected);
            assert_eq!(source.skipped(), 3);
            Result::<()>::Ok(())
        })
        .unwrap();
}

/// A source that counts what is asked of it.
struct Counting<'a> {
    rows: BufferSource<'a>,
    cells: Cell<u64>,
    ranges: Cell<u64>,
    may_match: bool,
}

impl RowSource for Counting<'_> {
    fn row_count(&self) -> u64 {
        self.rows.row_count()
    }

    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
        self.cells.set(self.cells.get() + 1);
        self.rows.cell(row, column)
    }

    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        self.rows.with_entry(cell, f)
    }

    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>> {
        self.ranges.set(self.ranges.get() + 1);
        self.rows.range(column, lo, hi)
    }

    fn may_match_range(&self, _: usize, _: u64, _: u64) -> bool {
        self.may_match
    }
}

/// A collision of the hashes the text indexes are keyed by, simulated: the filter asks for one text with the hash
/// of another, so the index's list holds rows of the other text. `Hash` returns them; `HashAndBytes` compares the
/// text and returns none. Without a collision both give the same rows.
#[test]
fn hashed_lists_are_checked_byte_for_byte_unless_hash_only() {
    let (frame, words) = frame(1000);
    let schema = Schema::new(vec![
        Column::new("id", ColumnType::U64),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("msg", ColumnType::String).index_words().case_insensitive(),
    ])
    .unwrap();
    let index = frame.with_inner(|inner| crate::index::build_index(&BufferSource::all(inner), &schema, &words)).unwrap();
    let index = SegmentIndex::from_vec(index).unwrap();
    let run = |prepared: &[Prepared], text_match| {
        frame.with_inner(|inner| evaluate(&BufferSource::all(inner), Some(&index), &words, prepared, text_match)).unwrap()
    };
    let warn_rows = filtered(&frame, |r| text(&r[1]) == Some("warn"));
    let timeout_rows = filtered(&frame, |r| text(&r[2]).is_some_and(|t| t.contains("timeout")));
    assert!(!warn_rows.is_empty() && !timeout_rows.is_empty());

    // "INFO" with the hash of "warn"
    let equals = [Prepared::Equals { column: 1, target: Target::Text { text: "INFO".into(), hash: xxh3(b"warn", 0) } }];
    assert_eq!(run(&equals, TextMatch::Hash), warn_rows, "hash only: the rows of the other text");
    assert!(run(&equals, TextMatch::HashAndBytes).is_empty(), "checked: none of them is INFO");
    // "disk", case-insensitive, with the fold hash of "timeout"
    let word = [Prepared::WordMulti {
        column: 2,
        ordinal: words.lookup("disk"),
        fold_hash: fold_hash("timeout"),
        folded: "disk".into(),
        ci: true,
        char_fold: false,
        word: "disk".into(),
        inline: false,
    }];
    assert_eq!(run(&word, TextMatch::Hash), timeout_rows);
    assert!(run(&word, TextMatch::HashAndBytes).is_empty());

    for query in [Query::new().equals(1, Value::Str("warn")), Query::new().word_ci(2, "TIMEOUT"), Query::new().word_ci(2, "absent")] {
        let prepared = prepare(&query, &schema, &words, &TokenizerOptions::default()).unwrap();
        let (hash, bytes) = (run(&prepared, TextMatch::Hash), run(&prepared, TextMatch::HashAndBytes));
        assert_eq!(hash, bytes, "{query:?}");
        assert_eq!(bytes, frame.with_inner(|inner| evaluate(&BufferSource::all(inner), None, &words, &prepared, TextMatch::Hash)).unwrap());
    }
}

#[test]
fn a_short_list_checks_the_range_row_by_row_and_a_range_nothing_holds_reads_nothing() {
    let (frame, words) = frame(4000);
    // an index of the rows, so that the word filters give lists
    let schema = Schema::new(vec![
        Column::new("id", ColumnType::U64),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("msg", ColumnType::String).index_words(),
    ])
    .unwrap();
    let index = frame.with_inner(|inner| crate::index::build_index(&BufferSource::all(inner), &schema, &words)).unwrap();
    let index = SegmentIndex::from_vec(index).unwrap();
    let run = |query: &Query, may_match: bool| {
        let prepared = prepare(query, &schema, &words, &TokenizerOptions::default()).unwrap();
        frame.with_inner(|inner| {
            let source = Counting { rows: BufferSource::all(inner), cells: Cell::new(0), ranges: Cell::new(0), may_match };
            let found = evaluate(&source, Some(&index), &words, &prepared, TextMatch::default()).unwrap();
            (found, source.cells.get(), source.ranges.get())
        })
    };
    let range = |query: Query| query.range(0, Some(Value::U64(100)), Some(Value::U64(3000)));
    // one row in a hundred holds the word
    let rare = range(Query::new().word(2, "timeout"));
    let expected: Vec<u32> = (100..=3000).filter(|id| id % 100 == 3).collect();
    let (found, cells, ranges) = run(&rare, true);
    assert_eq!((found, ranges), (expected.clone(), 0), "the range was checked on the rows the index left");
    assert!(cells > 0);
    // a filter that leaves most rows: the range is a list
    let common = range(Query::new().word(2, "ms"));
    let (found, _, ranges) = run(&common, true);
    assert_eq!(ranges, 1);
    assert_eq!(found, (100..=3000).filter(|id| id % 10 != 0).collect::<Vec<u32>>());
    assert_eq!(cells, 40, "one cell for each of the 40 rows the index left");
    // a range alone is a list, as before
    assert_eq!(run(&range(Query::new()), true).2, 1);
    // a range the source says it does not hold: nothing is asked of it
    assert_eq!(run(&rare, false), (Vec::new(), 0, 0));
}

#[test]
fn query_builder() {
    let q = Query::new().word(1, "a").word_ci(1, "b").phrase(2, "c d").equals(0, Value::I64(1)).range(0, Some(Value::I64(1)), None);
    assert_eq!(q.filters.len(), 5);
    assert_eq!(q.filters[4], Filter::Range { column: 0, min: Some(OwnedValue::I64(1)), max: None });
}
