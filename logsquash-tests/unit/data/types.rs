use super::*;

#[test]
fn codes_round_trip() {
    for code in 0..=255u8 {
        match ColumnType::from_code(code) {
            Some(t) => assert_eq!(t.code(), code),
            None => assert!(code == 0 || code > 21),
        }
    }
}

#[test]
fn owned_and_borrowed_convert() {
    let blob = [1u8, 2, 3];
    let v = Value::Blob(&blob);
    assert_eq!(v.to_owned_value().as_value(), v);
    assert_eq!(Value::Str("é").to_owned_value(), OwnedValue::Str("é".into()));
}
