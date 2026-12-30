use super::*;
use crate::cell;
use crate::dataframe::DataFrame;
use crate::query::BufferSource;
use crate::schema::Column;
use crate::types::Value;
use std::sync::Arc;

fn shared() -> Arc<Words> {
    Words::new(1 << 20)
}

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("n", ColumnType::I64).index_equality(),
        Column::new("msg", ColumnType::String).index_words().case_insensitive().index_equality(),
        Column::new("plain", ColumnType::String),
    ])
    .unwrap()
}

fn frame(shared: &Arc<Words>) -> DataFrame {
    let frame = DataFrame::new(schema(), shared.clone());
    for i in 0..50i64 {
        let msg = format!("Error code {} in Module{}", i % 3, i % 4);
        let row = [Value::I64(i % 5), if i % 7 == 0 { Value::Null } else { Value::Str(&msg) }, Value::Str("x y z")];
        frame.push_row(&row).unwrap();
    }
    frame
}

fn built(frame: &DataFrame, shared: &Arc<Words>) -> SegmentIndex {
    SegmentIndex::from_vec(frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), shared)).unwrap()).unwrap()
}

fn encode_postings(rows: &[u32], out: &mut Vec<u8>) {
    let mut previous = 0u32;
    for (i, &row) in rows.iter().enumerate() {
        varint::put(out, u64::from(if i == 0 { row } else { row - previous }));
        previous = row;
    }
}

/// The builder of the index until 0.9.0, kept as what the files are compared with: a vector of row numbers for each
/// key, and the words of every distinct entry of a column, all held until the file is put together.
fn first_builder(src: &impl RowSource, schema: &Schema, words: &Words) -> Result<Vec<u8>> {
    let mut tables: Vec<(u32, u8, BTreeMap<u64, Vec<u32>>)> = Vec::new();
    let mut fold_of: HashMap<u32, u64> = HashMap::new();
    for (c, column) in schema.columns().iter().enumerate() {
        let flags = column.flags;
        let is_string = column.ty == ColumnType::String;
        let (want_words, want_fold, want_equal) =
            (flags.index_words && is_string, flags.case_insensitive && is_string, flags.index_equality);
        if !(want_words || want_fold || want_equal) {
            continue;
        }
        let (mut word_lists, mut fold_lists, mut equal_lists) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::<u64, Vec<u32>>::new());
        let mut entries: HashMap<u64, EntryInfo> = HashMap::new();
        for row in 0..src.row_count() as usize {
            let (cell, null) = src.cell(row as u64, c)?;
            if null {
                continue;
            }
            if !is_string {
                equal_lists.entry(cell).or_default().push(row as u32);
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(slot) = entries.entry(cell) {
                let mut info = EntryInfo::default();
                src.with_entry(cell, |tail| {
                    if want_words || want_fold {
                        info.ordinals =
                            symbols(tail)?.into_iter().filter_map(|s| if let Symbol::Word(o) = s { Some(o) } else { None }).collect();
                        info.ordinals.sort_unstable();
                        info.ordinals.dedup();
                    }
                    if !(want_fold || want_equal) {
                        return Ok(());
                    }
                    if want_fold {
                        for &ordinal in &info.ordinals {
                            let word = words.get(ordinal).ok_or_else(|| Error::Corrupt("unknown word ordinal"))?;
                            info.folds.push(*fold_of.entry(ordinal).or_insert_with(|| fold_hash(word)));
                        }
                        info.folds.sort_unstable();
                        info.folds.dedup();
                    }
                    if want_equal {
                        let mut text = Vec::new();
                        decode_with(words, tail, &mut text)?;
                        info.text_hash = xxh3(&text, 0);
                    }
                    Ok(())
                })?;
                slot.insert(info);
            }
            let info = &entries[&cell];
            if want_words {
                info.ordinals.iter().for_each(|&o| word_lists.entry(u64::from(o)).or_insert_with(Vec::new).push(row as u32));
            }
            if want_fold {
                info.folds.iter().for_each(|&h| fold_lists.entry(h).or_insert_with(Vec::new).push(row as u32));
            }
            if want_equal {
                equal_lists.entry(info.text_hash).or_default().push(row as u32);
            }
        }
        if want_words {
            tables.push((c as u32, KIND_WORD, word_lists));
        }
        if want_fold {
            tables.push((c as u32, KIND_FOLD, fold_lists));
        }
        if want_equal {
            tables.push((c as u32, KIND_EQUAL, equal_lists));
        }
    }

    let header_len = MAGIC.len() + 4 + TABLE_ENTRY * tables.len();
    let mut body = Vec::new();
    let mut table = Writer::new();
    for (column, kind, lists) in &tables {
        let (mut directory, mut postings) = (Writer::new(), Vec::new());
        for (key, rows) in lists {
            directory.u64(*key);
            directory.u64(postings.len() as u64);
            directory.u32(rows.len() as u32);
            encode_postings(rows, &mut postings);
        }
        let dir_offset = (header_len + body.len()) as u64;
        table.u32(*column);
        table.u8(*kind);
        table.u64(dir_offset);
        table.u32(lists.len() as u32);
        table.u64(dir_offset + directory.buf.len() as u64);
        table.u64(postings.len() as u64);
        body.extend_from_slice(&directory.buf);
        body.extend_from_slice(&postings);
    }
    let mut out = Vec::with_capacity(header_len + body.len() + 8);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(tables.len() as u32).to_le_bytes());
    out.extend_from_slice(&table.buf);
    out.extend_from_slice(&body);
    let checksum = xxh3(&out, 0);
    out.extend_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

/// The file is the one the first builder wrote, byte for byte, whatever the memo keeps: with room for every entry,
/// for a few, and for none (every entry is then read again for each of its rows).
#[test]
fn the_index_file_is_the_one_the_first_builder_wrote() {
    let shared = shared();
    let wide = Schema::new(vec![
        Column::new("n", ColumnType::I64).index_equality(),
        Column::new("msg", ColumnType::String).index_words().case_insensitive().index_equality(),
        Column::new("plain", ColumnType::String),
        Column::new("words", ColumnType::String).index_words(),
        Column::new("fold", ColumnType::String).case_insensitive(),
        Column::new("key", ColumnType::String).index_equality(),
    ])
    .unwrap();
    let frame = DataFrame::new(wide, shared.clone());
    for i in 0..400i64 {
        // texts that repeat (the memo answers), texts that differ in every row, nulls, and a word in every row
        let msg = format!("Error code {} in Module{} at step {}", i % 3, i % 4, if i % 2 == 0 { i } else { 0 });
        let long = format!("row {i} token{} Mixed{} {}", i * 7, i % 11, "filler words here ".repeat((i % 5) as usize));
        let key = format!("id-{}", i % 50);
        let row = [
            Value::I64(i % 5),
            if i % 7 == 0 { Value::Null } else { Value::Str(&msg) },
            Value::Str("x y z"),
            Value::Str(&long),
            if i % 3 == 0 { Value::Null } else { Value::Str(&long) },
            Value::Str(&key),
        ];
        frame.push_row(&row).unwrap();
    }
    for frame in [&frame, &self::frame(&shared), &DataFrame::new(schema(), shared.clone())] {
        let expected = frame.with_inner(|i| first_builder(&BufferSource::all(i), frame.schema(), &shared)).unwrap();
        for memo_limit in [MEMO_BYTES, 600, 0] {
            let built = frame.with_inner(|i| build_index_within(&BufferSource::all(i), frame.schema(), &shared, memo_limit)).unwrap();
            assert!(built == expected, "a memo of {memo_limit} bytes: the file differs");
            SegmentIndex::from_vec(built).unwrap().verify().unwrap();
        }
    }
}

/// The length a list states for the directory is the length it writes, for a first row of every size.
#[test]
fn a_posting_list_takes_the_bytes_it_says() {
    for first in [0u32, 1, 127, 128, 16_383, 16_384, 2_097_151, 2_097_152, 268_435_455, 268_435_456, u32::MAX - 300] {
        let mut list = Postings::default();
        let rows = [first, first + 1, first + 200, first + 300];
        rows.iter().for_each(|&row| list.push(row));
        let (mut written, mut expected) = (Vec::new(), Vec::new());
        list.write(&mut written);
        encode_postings(&rows, &mut expected);
        assert_eq!((written.len(), &written, list.count), (list.encoded_len(), &expected, 4), "first row {first}");
    }
}

/// The count of a list reads exactly up to the start of the next list (or the end of the section): a damaged count that
/// is 0, or one more, is `Corrupt`, not an empty list or the first row of the next key (the index is checked against its
/// checksum only by `verify`, not by a query).
#[test]
fn a_damaged_posting_count_is_corrupt_not_a_shorter_or_longer_list() {
    let shared = shared();
    let frame = frame(&shared);
    let bytes = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &shared)).unwrap();
    let term = *SegmentIndex::from_vec(bytes.clone()).unwrap().term(0, KIND_EQUAL).unwrap();
    let key = u64::from_le_bytes(bytes[term.dir_offset..term.dir_offset + 8].try_into().unwrap());
    let count_at = term.dir_offset + 16;
    let original = u32::from_le_bytes(bytes[count_at..count_at + 4].try_into().unwrap());
    assert_eq!(original, 10);
    assert_eq!(SegmentIndex::from_vec(bytes.clone()).unwrap().postings(0, KIND_EQUAL, key).unwrap().unwrap().len(), 10);
    for damaged in [0, original - 1, original + 1, u32::MAX] {
        let mut changed = bytes.clone();
        changed[count_at..count_at + 4].copy_from_slice(&damaged.to_le_bytes());
        let index = SegmentIndex::from_vec(changed).unwrap();
        assert!(matches!(index.postings(0, KIND_EQUAL, key), Err(Error::Corrupt(_))), "count {damaged}");
    }
}

#[test]
fn postings_match_a_brute_force_scan() {
    let shared = shared();
    let frame = frame(&shared);
    let index = built(&frame, &shared);
    index.verify().unwrap();
    assert!(index.has(0, KIND_EQUAL) && index.has(1, KIND_WORD) && index.has(1, KIND_FOLD) && index.has(1, KIND_EQUAL));
    assert!(!index.has(2, KIND_WORD) && !index.has(0, KIND_WORD));

    fn expect(pred: impl Fn(i64) -> bool) -> Vec<u32> {
        (0..50i64).filter(|&i| pred(i)).map(|i| i as u32).collect()
    }
    let words = &shared;
    let ordinal = |w: &str| u64::from(words.lookup(w).unwrap());
    assert_eq!(index.postings(1, KIND_WORD, ordinal("Error")).unwrap().unwrap(), expect(|i| i % 7 != 0));
    assert_eq!(index.postings(1, KIND_WORD, ordinal("Module2")).unwrap().unwrap(), expect(|i| i % 7 != 0 && i % 4 == 2));
    assert_eq!(index.postings(1, KIND_FOLD, fold_hash("module2")).unwrap().unwrap(), expect(|i| i % 7 != 0 && i % 4 == 2));
    assert_eq!(index.postings(1, KIND_FOLD, fold_hash("ERROR")).unwrap().unwrap(), expect(|i| i % 7 != 0));
    assert_eq!(index.postings(0, KIND_EQUAL, cell::from_signed(3)).unwrap().unwrap(), expect(|i| i % 5 == 3));
    let text_hash = xxh3(b"Error code 1 in Module1", 0);
    assert_eq!(index.postings(1, KIND_EQUAL, text_hash).unwrap().unwrap(), expect(|i| i % 7 != 0 && i % 3 == 1 && i % 4 == 1));
    assert_eq!(index.postings(1, KIND_WORD, 999_999).unwrap(), None);
    assert_eq!(index.postings(2, KIND_WORD, 0).unwrap(), None);
}

#[test]
fn files_round_trip_and_damage_is_detected() {
    let shared = shared();
    let frame = frame(&shared);
    let words = &shared;
    let bytes = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &*words)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.idx");
    std::fs::write(&path, &bytes).unwrap();
    let index = SegmentIndex::open(&path).unwrap();
    index.verify().unwrap();
    assert!(index.postings(0, KIND_EQUAL, cell::from_signed(0)).unwrap().is_some());
    drop(index);

    let mut bad = bytes.clone();
    let middle = bad.len() - 20;
    bad[middle] ^= 0xff;
    std::fs::write(&path, &bad).unwrap();
    assert!(SegmentIndex::open(&path).unwrap().verify().is_err());
    for cut in [0, 5, 11, bytes.len() / 2, bytes.len() - 1] {
        std::fs::write(&path, &bytes[..cut]).unwrap();
        assert!(SegmentIndex::open(&path).is_err() || cut == bytes.len() - 1, "cut {cut}");
    }
    let mut wrong_magic = bytes.clone();
    wrong_magic[0] = b'X';
    std::fs::write(&path, &wrong_magic).unwrap();
    assert!(SegmentIndex::open(&path).is_err());
}

/// Damage that only `verify` would see: the open does not check the checksum, so a lookup meets it.
#[test]
fn a_damaged_posting_list_is_corrupt_not_a_huge_allocation_or_a_duplicate_row() {
    let shared = shared();
    let frame = frame(&shared);
    let bytes = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &shared)).unwrap();
    let term = *SegmentIndex::from_vec(bytes.clone()).unwrap().term(0, KIND_EQUAL).unwrap();
    // the first key of the term: n = 0, rows 0, 5, 10, ... (deltas 0, 5, 5, ...)
    let key = u64::from_le_bytes(bytes[term.dir_offset..term.dir_offset + 8].try_into().unwrap());
    let (offset_at, count_at) = (term.dir_offset + 8, term.dir_offset + 16);
    let offset = u64::from_le_bytes(bytes[offset_at..offset_at + 8].try_into().unwrap()) as usize;

    let mut huge_count = bytes.clone();
    huge_count[count_at..count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    let index = SegmentIndex::from_vec(huge_count).unwrap();
    assert!(matches!(index.postings(0, KIND_EQUAL, key), Err(Error::Corrupt(_))));

    let mut zero_delta = bytes.clone();
    assert_eq!(zero_delta[term.post_offset + offset + 1], 5, "the second delta");
    zero_delta[term.post_offset + offset + 1] = 0;
    let index = SegmentIndex::from_vec(zero_delta).unwrap();
    assert!(matches!(index.postings(0, KIND_EQUAL, key), Err(Error::Corrupt(_))));
}

#[test]
fn compressed_index_files_open_like_plain_ones() {
    let shared = shared();
    let frame = frame(&shared);
    let words = &shared;
    let raw = frame.with_inner(|i| build_index(&BufferSource::all(i), frame.schema(), &*words)).unwrap();
    let packed = compress_index(&raw, 3).unwrap();
    assert!(packed.len() < raw.len());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("z.idx");
    std::fs::write(&path, &packed).unwrap();
    let index = SegmentIndex::open(&path).unwrap();
    index.verify().unwrap();
    let plain = SegmentIndex::from_vec(raw).unwrap();
    for key in 0..5 {
        let key = cell::from_signed(key);
        assert_eq!(index.postings(0, KIND_EQUAL, key).unwrap(), plain.postings(0, KIND_EQUAL, key).unwrap());
    }
    std::fs::write(&path, &packed[..packed.len() - 3]).unwrap();
    assert!(SegmentIndex::open(&path).is_err());
}

#[test]
fn word_table_looks_up_words_and_prefixes() {
    let shared = shared();
    let mut writer = shared.writer().unwrap();
    for w in ["banana", "apple", "applesauce", "Apple", "cherry", "app", "zebra"] {
        writer.intern(w).unwrap();
    }
    writer.publish();
    drop(writer);
    let store = &shared;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.idx");
    std::fs::write(&path, WordTable::encode(store)).unwrap();
    let table = WordTable::open(&path).unwrap();
    table.verify().unwrap();
    assert_eq!(table.lookup(store, "cherry"), store.lookup("cherry"));
    assert_eq!(table.lookup(store, "cherries"), None);
    assert_eq!(table.prefix(store, "app", 10), ["app", "apple", "applesauce"]);
    assert_eq!(table.prefix(store, "app", 2), ["app", "apple"]);
    assert_eq!(table.prefix(store, "", 100).len(), 7);
    assert!(table.prefix(store, "q", 5).is_empty());
    std::fs::write(&path, b"junk").unwrap();
    assert!(WordTable::open(&path).is_err());
}
