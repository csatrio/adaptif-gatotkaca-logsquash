use super::*;

#[test]
fn validation() {
    let ok =
        vec![Column::new("a", ColumnType::String).json_escapes(), Column::new("t", ColumnType::TimestampMs).text_format("builtin:clf")];
    let schema = Schema::new(ok).unwrap();
    assert_eq!((schema.len(), schema.column_index("t"), schema.column_index("x")), (2, Some(1), None));
    let bad = |cols: Vec<Column>| matches!(Schema::new(cols), Err(Error::InvalidSchema(_)));
    assert!(bad(vec![]));
    assert!(bad(vec![Column::new("", ColumnType::I8)]));
    assert!(bad(vec![Column::new("a", ColumnType::I8), Column::new("a", ColumnType::I8)]));
    assert!(bad(vec![Column::new("a", ColumnType::I8).json_escapes()]));
    assert!(bad(vec![Column::new("a", ColumnType::Blob).index_equality()]));
    assert!(bad(vec![Column::new("a", ColumnType::String).text_format("x")]));
}
