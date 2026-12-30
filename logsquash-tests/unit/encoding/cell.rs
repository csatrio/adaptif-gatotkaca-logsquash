use super::*;
use proptest::prelude::*;

#[test]
fn signed_floats_and_tz_keep_their_order() {
    let signed = [i64::MIN, -5, -1, 0, 1, 5, i64::MAX];
    assert!(signed.windows(2).all(|w| from_signed(w[0]) < from_signed(w[1])));
    let floats = [f64::NEG_INFINITY, -1e300, -1.5, -0.0, 0.0, 1e-300, 2.5, f64::INFINITY];
    assert!(floats.windows(2).all(|w| from_f64(w[0]) < from_f64(w[1])));
    let floats32 = [f32::NEG_INFINITY, -2.5, -0.0, 0.0, 1.5, f32::INFINITY];
    assert!(floats32.windows(2).all(|w| from_f32(w[0]) < from_f32(w[1])));
    assert!(from_tz(1000, 420) < from_tz(1000, 421));
    assert!(from_tz(1000, 600) < from_tz(1001, -600));
}

#[test]
fn tz_range() {
    assert!(from_tz(-(1 << 47), 0).is_some() && from_tz((1 << 47) - 1, 0).is_some());
    assert!(from_tz(1 << 47, 0).is_none() && from_tz(-(1 << 47) - 1, 0).is_none());
    assert_eq!(to_tz(from_tz(-1, -720).unwrap()), (-1, -720));
}

#[test]
fn range_and_type_errors() {
    let t = |ty, v: Value| encode(ty, "c", &v);
    assert!(matches!(t(ColumnType::I8, Value::I64(300)), Err(Error::ValueOutOfRange { .. })));
    assert!(matches!(t(ColumnType::U8, Value::I32(-1)), Err(Error::ValueOutOfRange { .. })));
    assert!(matches!(t(ColumnType::I64, Value::U64(u64::MAX)), Err(Error::ValueOutOfRange { .. })));
    assert!(matches!(t(ColumnType::F32, Value::F64(0.1)), Err(Error::ValueOutOfRange { .. })));
    assert!(matches!(t(ColumnType::I64, Value::Str("1")), Err(Error::TypeMismatch { .. })));
    assert!(matches!(t(ColumnType::TimestampMs, Value::TimestampSec(1)), Err(Error::TypeMismatch { .. })));
    assert!(matches!(t(ColumnType::TimeOfDay, Value::TimeOfDay(NANOS_PER_DAY)), Err(Error::ValueOutOfRange { .. })));
    assert_eq!(t(ColumnType::I8, Value::U64(127)).unwrap(), Some(from_signed(127)));
    assert_eq!(t(ColumnType::F32, Value::F64(0.5)).unwrap(), Some(from_f32(0.5)));
    assert_eq!(t(ColumnType::Date, Value::Null).unwrap(), None);
}

proptest! {
    #[test]
    fn signed_order_and_round_trip(a: i64, b: i64) {
        prop_assert_eq!(to_signed(from_signed(a)), a);
        prop_assert_eq!(a.cmp(&b), from_signed(a).cmp(&from_signed(b)));
    }

    #[test]
    fn f64_order_and_bit_exact_round_trip(abits: u64, bbits: u64) {
        let (a, b) = (f64::from_bits(abits), f64::from_bits(bbits));
        prop_assert_eq!(to_f64(from_f64(a)).to_bits(), abits);
        prop_assert_eq!(a.total_cmp(&b), from_f64(a).cmp(&from_f64(b)));
    }

    #[test]
    fn f32_order_and_bit_exact_round_trip(abits: u32, bbits: u32) {
        let (a, b) = (f32::from_bits(abits), f32::from_bits(bbits));
        prop_assert_eq!(to_f32(from_f32(a)).to_bits(), abits);
        prop_assert_eq!(a.total_cmp(&b), from_f32(a).cmp(&from_f32(b)));
    }

    #[test]
    fn tz_round_trip(millis in -(1i64 << 47)..(1i64 << 47), offset: i16) {
        prop_assert_eq!(to_tz(from_tz(millis, offset).unwrap()), (millis, offset));
    }
}
