use super::*;
use proptest::prelude::*;

fn ts(ty: ColumnType, spec: &str, text: &str) -> OwnedValue {
    parse(ty, spec, text).unwrap_or_else(|e| panic!("{text:?}: {e}"))
}

fn reason(result: Result<OwnedValue>) -> String {
    match result {
        Err(Error::DateParse { reason, .. }) => reason,
        other => panic!("expected a DateParse error, got {other:?}"),
    }
}

// 2026-11-21T10:15:30Z
const SECS: i64 = 1_795_256_130;

/// The first second of an i64 of nanoseconds: whole seconds rounded down times 10^9 is below the range, the count
/// is not.
#[test]
fn the_first_second_of_the_nanosecond_range_parses() {
    for nanos in [i64::MIN, i64::MIN + 1, i64::MIN + 854_775_807, i64::MIN + 854_775_808, i64::MAX] {
        let value = OwnedValue::TimestampNs(nanos);
        let text = format(ColumnType::TimestampNs, "", &value).unwrap();
        assert_eq!(parse(ColumnType::TimestampNs, "", &text).map_err(|e| e.to_string()), Ok(value), "{text}");
    }
    assert_eq!(reason(parse(ColumnType::TimestampNs, "", "1677-09-21T00:12:43.145224191Z")), "outside the range of the column");
}

/// A literal point before fields of digits is not a fraction, also in a pattern that has one elsewhere (or only
/// the letter); a fraction of more than nine digits still is refused.
#[test]
fn a_literal_dot_before_digits_is_not_a_fraction_when_the_pattern_has_an_f() {
    for (ty, spec, value) in [
        (ColumnType::TimestampMs, "strftime:%Y.%m%d%H%M%S%.3f", OwnedValue::TimestampMs(SECS * 1000 + 123)),
        (ColumnType::TimestampSec, "strftime:ref.%Y%m%d%H%M%S", OwnedValue::TimestampSec(SECS)),
        (ColumnType::TimeOfDay, "strftime:of.%H%M%S%f", OwnedValue::TimeOfDay(36_930_000_000_123)),
        // a whole minute: the fields of digits end in zeros
        (ColumnType::TimestampMs, "strftime:%Y.%m%d%H%M%S%.3f", OwnedValue::TimestampMs((SECS - 30) * 1000 + 123)),
        (ColumnType::TimestampNs, "strftime:%Y.%m%d%H%M%S%.f", OwnedValue::TimestampNs(0)),
        (ColumnType::TimestampSec, "strftime:ref.%Y%m%d%H%M%S", OwnedValue::TimestampSec(0)),
        (ColumnType::TimeOfDay, "strftime:of.%H%M%S%f", OwnedValue::TimeOfDay(0)),
    ] {
        let text = format(ty, spec, &value).unwrap();
        assert_eq!(parse(ty, spec, &text).map_err(|e| e.to_string()), Ok(value), "{spec}: {text}");
    }
    for (ty, spec, text) in [
        (ColumnType::TimestampNs, "strftime:%Y.%m%d%H%M%S%.f", "2026.1121101530.0000000001"),
        (ColumnType::TimestampNs, "strftime:%s%.f", "1795256130.1234567891"),
        (ColumnType::TimestampNs, "strftime:%s%.f", "-5.1234567891"),
        (ColumnType::TimeOfDay, "strftime:%H:%M:%S%.f", "10:15:30.0000000000"),
        (ColumnType::TimestampNs, "strftime:%+", "2026-11-21T10:15:30.1234567891+00:00"),
    ] {
        assert_eq!(reason(parse(ty, spec, text)), "finer than a nanosecond", "{spec}: {text}");
    }
}

/// A count of seconds with a fraction, before 1970: chrono writes `-1.999` for a millisecond before it and reads no
/// negative count.
#[test]
fn seconds_since_1970_with_a_fraction_round_trip_before_1970() {
    for (millis, text) in [(-1i64, "-0.001"), (-1500, "-1.500"), (-86_400_000, "-86400.000"), (-999, "-0.999"), (1500, "1.500")] {
        let value = OwnedValue::TimestampMs(millis);
        assert_eq!(format(ColumnType::TimestampMs, "strftime:%s%.3f", &value).unwrap(), text);
        assert_eq!(parse(ColumnType::TimestampMs, "strftime:%s%.3f", text).map_err(|e| e.to_string()), Ok(value), "{text}");
    }
    for (nanos, text) in [(-1i64, "-0.000000001"), (-1_500_000_000, "-1.500"), (-2_000_001_000, "-2.000001"), (-3_000_000_000, "-3")] {
        let value = OwnedValue::TimestampNs(nanos);
        assert_eq!(format(ColumnType::TimestampNs, "strftime:%s%.f", &value).unwrap(), text);
        assert_eq!(parse(ColumnType::TimestampNs, "strftime:%s%.f", text).map_err(|e| e.to_string()), Ok(value), "{text}");
    }
    assert_eq!(ts(ColumnType::TimestampNs, "strftime:%s%.9f", "-1.5"), OwnedValue::TimestampNs(-1_500_000_000));
    for text in ["-", "-.5", "-1.", "-1.5x", "--1.5", "-1.5.5"] {
        assert!(parse(ColumnType::TimestampNs, "strftime:%s%.f", text).is_err(), "{text}");
    }
    assert!(parse(ColumnType::TimestampSec, "strftime:%s", "-1.0").is_err());
    // a sign that `%s` alone always read
    for (text, secs) in [("5", 5), ("-5", -5), ("+5", 5), ("+0", 0), ("-0", 0)] {
        assert_eq!(ts(ColumnType::TimestampSec, "strftime:%s", text), OwnedValue::TimestampSec(secs), "{text}");
    }
    assert_eq!(ts(ColumnType::TimestampMs, "strftime:%s%.f", "+1.5"), OwnedValue::TimestampMs(1500));
    assert_eq!(reason(parse(ColumnType::TimestampSec, "strftime:%s%.f", "-1.5")), "finer than the precision of the column");
}

/// A zoned timestamp whose instant chrono holds and whose local time it does not: an error, where chrono panics.
#[test]
fn a_local_time_past_the_range_of_chrono_is_an_error() {
    let value = OwnedValue::TimestampTz { millis: 8_210_266_876_799_000, offset_minutes: 1 };
    for spec in ["", "builtin:clf", "strftime:%Y-%m-%d %H:%M:%S %z"] {
        let text = format(ColumnType::TimestampTz, spec, &value);
        assert!(matches!(text, Err(Error::DateParse { .. })), "{spec}: {text:?}");
    }
}

#[test]
fn strftime_s_round_trips_a_pre_epoch_timestamp() {
    for secs in [-1, -86_400, 0, SECS] {
        let value = OwnedValue::TimestampSec(secs);
        let text = format(ColumnType::TimestampSec, "strftime:%s", &value).unwrap();
        assert_eq!(parse(ColumnType::TimestampSec, "strftime:%s", &text).unwrap(), value, "{text}");
    }
}

#[test]
fn iso_text_with_a_signed_year_and_z_round_trips() {
    for year in [-1, 0, 10_000, 9999] {
        let secs = NaiveDate::from_ymd_opt(year, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
        let value = OwnedValue::TimestampSec(secs);
        let text = format(ColumnType::TimestampSec, "", &value).unwrap();
        assert_eq!(parse(ColumnType::TimestampSec, "", &text).unwrap(), value, "{text}");
    }
}

/// The check for a fraction finer than a nanosecond looks at formats that have a fraction only: a point before `%s` is a
/// literal one.
#[test]
fn a_literal_dot_before_a_long_field_is_not_a_fraction() {
    assert_eq!(ts(ColumnType::TimestampSec, "strftime:%Y.%s", "2026.1795256130"), OwnedValue::TimestampSec(SECS));
    assert_eq!(
        reason(parse(ColumnType::TimestampNs, "strftime:%Y-%m-%d %H:%M:%S%.f", "2026-11-21 10:15:30.1234567891")),
        "finer than a nanosecond"
    );
}

/// chrono skips every fraction digit after the ninth without an error; the column must not store such text as if the
/// digits were not there.
#[test]
fn a_fraction_finer_than_a_nanosecond_is_rejected_not_truncated() {
    for (ty, text) in [
        (ColumnType::TimestampNs, "2026-11-21T10:15:30.1234567891Z"),
        (ColumnType::TimestampMs, "2026-11-21T10:15:30.0000000001Z"),
        (ColumnType::TimestampSec, "2026-11-21 10:15:30.0000000001"),
        (ColumnType::TimeOfDay, "10:15:30.0000000001"),
    ] {
        assert_eq!(reason(parse(ty, "", text)), "finer than a nanosecond", "{ty:?} {text}");
    }
    assert_eq!(
        ts(ColumnType::TimestampNs, "", "2026-11-21T10:15:30.123456789Z"),
        OwnedValue::TimestampNs(SECS * 1_000_000_000 + 123_456_789)
    );
    // a point that is not a fraction is none of this: day.month.year with a long year-like run stays a parse error only
    assert_eq!(ts(ColumnType::Date, "strftime:%d.%m.%Y", "21.11.2026"), ts(ColumnType::Date, "", "2026-11-21"));
}

#[test]
fn iso_8601_in_its_common_shapes() {
    use ColumnType::*;
    assert_eq!(ts(TimestampMs, "", "2026-11-21T10:15:30.123Z"), OwnedValue::TimestampMs(SECS * 1000 + 123));
    assert_eq!(ts(TimestampMs, "", "2026-11-21T17:15:30.123+07:00"), OwnedValue::TimestampMs(SECS * 1000 + 123));
    assert_eq!(ts(TimestampMs, "builtin:iso8601", "2026-11-21 17:15:30.123+0700"), OwnedValue::TimestampMs(SECS * 1000 + 123));
    assert_eq!(ts(TimestampSec, "", "2026-11-21T10:15:30"), OwnedValue::TimestampSec(SECS)); // no offset: UTC
    assert_eq!(ts(TimestampSec, "", "2026-11-21 10:15:30"), OwnedValue::TimestampSec(SECS));
    assert_eq!(ts(TimestampSec, "", "2026-11-21"), OwnedValue::TimestampSec(SECS - 10 * 3600 - 15 * 60 - 30));
    assert_eq!(ts(TimestampSec, "", "1969-12-31T23:59:59Z"), OwnedValue::TimestampSec(-1));
    assert_eq!(ts(TimestampUs, "", "2026-11-21T10:15:30.123456Z"), OwnedValue::TimestampUs(SECS * 1_000_000 + 123_456));
    assert_eq!(ts(TimestampNs, "", "2026-11-21T10:15:30.123456789Z"), OwnedValue::TimestampNs(SECS * 1_000_000_000 + 123_456_789));
    assert_eq!(ts(Date, "", "2026-11-21"), OwnedValue::Date(20_778));
    assert_eq!(ts(Date, "", "1969-12-31"), OwnedValue::Date(-1));
    assert_eq!(ts(TimeOfDay, "", "10:15:30.5"), OwnedValue::TimeOfDay(36_930_500_000_000));
    assert_eq!(ts(TimeOfDay, "", "10:15"), OwnedValue::TimeOfDay(36_900_000_000_000));
}

#[test]
fn timestamp_with_zone_keeps_the_offset_in_minutes() {
    let tz = |text: &str| ts(ColumnType::TimestampTz, "", text);
    assert_eq!(tz("2026-11-21T17:15:30.123+07:00"), OwnedValue::TimestampTz { millis: SECS * 1000 + 123, offset_minutes: 420 });
    assert_eq!(tz("2026-11-21T10:15:30.123Z"), OwnedValue::TimestampTz { millis: SECS * 1000 + 123, offset_minutes: 0 });
    assert_eq!(tz("2026-11-21T10:15:30"), OwnedValue::TimestampTz { millis: SECS * 1000, offset_minutes: 0 }); // no offset: +00:00
    assert_eq!(tz("2026-11-21T05:45:30-04:30"), OwnedValue::TimestampTz { millis: SECS * 1000, offset_minutes: -270 });
}

#[test]
fn the_other_builtin_formats() {
    use ColumnType::*;
    assert_eq!(ts(TimestampSec, "builtin:rfc2822", "Sat, 21 Nov 2026 17:15:30 +0700"), OwnedValue::TimestampSec(SECS));
    assert_eq!(ts(TimestampSec, "builtin:rfc2822", "Sat, 21 Nov 2026 10:15:30 GMT"), OwnedValue::TimestampSec(SECS));
    assert_eq!(ts(TimestampSec, "builtin:clf", "21/Nov/2026:17:15:30 +0700"), OwnedValue::TimestampSec(SECS));
    assert_eq!(
        ts(TimestampTz, "builtin:clf", "21/Nov/2026:17:15:30 +0700"),
        OwnedValue::TimestampTz { millis: SECS * 1000, offset_minutes: 420 }
    );
    assert!(parse(TimestampSec, "builtin:clf", "2026-11-21T10:15:30Z").is_err());
    assert!(parse(TimestampSec, "", "21/Nov/2026:17:15:30 +0700").is_err());
}

#[test]
fn strftime_patterns_with_and_without_an_offset() {
    use ColumnType::*;
    assert_eq!(ts(TimestampSec, "strftime:%d.%m.%Y %H:%M:%S", "21.11.2026 10:15:30"), OwnedValue::TimestampSec(SECS)); // UTC
    assert_eq!(ts(TimestampSec, "strftime:%d.%m.%Y %H:%M:%S %z", "21.11.2026 17:15:30 +0700"), OwnedValue::TimestampSec(SECS));
    assert_eq!(ts(TimestampSec, "strftime:%d.%m.%Y %H:%M:%S %:z", "21.11.2026 17:15:30 +07:00"), OwnedValue::TimestampSec(SECS));
    assert_eq!(ts(TimestampSec, "strftime:%d.%m.%Y", "21.11.2026"), OwnedValue::TimestampSec(SECS - 36_930)); // date only: midnight
    assert_eq!(ts(Date, "strftime:%d/%m/%y", "21/11/26"), OwnedValue::Date(20_778));
    assert_eq!(ts(TimeOfDay, "strftime:%I:%M %p", "10:15 PM"), OwnedValue::TimeOfDay(22 * 3_600_000_000_000 + 15 * 60_000_000_000));
    assert!(parse(TimestampSec, "strftime:%d.%m.%Y", "2026-11-21").is_err());
}

#[test]
fn errors_for_what_cannot_be_stored_exactly() {
    use ColumnType::*;
    assert!(reason(parse(TimestampSec, "", "2026-11-21T10:15:30.5Z")).contains("precision"));
    assert!(reason(parse(TimestampMs, "", "2026-11-21T10:15:30.1234Z")).contains("precision"));
    assert!(reason(parse(TimestampUs, "", "2026-11-21T10:15:30.1234567Z")).contains("precision"));
    assert!(reason(parse(TimestampTz, "", "2026-11-21T10:15:30.123456Z")).contains("precision"));
    assert!(reason(parse(TimestampSec, "", "2026-11-21T23:59:60Z")).contains("leap"));
    assert!(reason(parse(TimeOfDay, "", "23:59:60")).contains("leap"));
    assert!(reason(parse(TimestampNs, "", "2300-01-01T00:00:00Z")).contains("range")); // past the nanosecond range
    assert!(reason(parse(TimestampNs, "", "1600-01-01T00:00:00Z")).contains("range"));
    for bad in ["", "yesterday", "2026-13-01", "2026-02-30", "2026-11-21T25:00:00Z", "10:15:30"] {
        assert!(parse(TimestampMs, "", bad).is_err(), "{bad:?}");
    }
    assert!(parse(Date, "", "2026-11-21T10:15:30Z").is_err());
    assert!(parse(TimeOfDay, "", "24:00:00").is_err());
    assert!(matches!(parse(I64, "", "1"), Err(Error::InvalidSchema(_))));
}

#[test]
fn specs_are_validated() {
    use ColumnType::*;
    for ok in ["", "builtin:iso8601", "builtin:rfc2822", "builtin:clf", "strftime:%Y-%m-%d %H:%M:%S%.3f %z"] {
        assert!(validate(TimestampMs, ok).is_ok(), "{ok:?}");
    }
    for bad in ["iso", "builtin:other", "strftime:", "strftime:%Q", "strftime:%"] {
        assert!(matches!(validate(TimestampMs, bad), Err(Error::InvalidSchema(_))), "{bad:?}");
    }
    assert!(validate(Date, "builtin:rfc2822").is_err() && validate(TimeOfDay, "builtin:clf").is_err());
    assert!(validate(Date, "strftime:%d.%m.%Y").is_ok() && validate(Date, "builtin:iso8601").is_ok());
}

#[test]
fn rfc2822_of_a_year_it_cannot_write_is_an_error_not_a_panic() {
    // milliseconds pushed into a seconds column by mistake: year 55840
    assert!(format(ColumnType::TimestampSec, "builtin:rfc2822", &OwnedValue::TimestampSec(1_700_000_000_000)).is_err());
    assert!(format(ColumnType::TimestampSec, "builtin:rfc2822", &OwnedValue::TimestampSec(-70_000_000_000)).is_err());
    // the edges of the years it can write
    assert!(format(ColumnType::TimestampSec, "builtin:rfc2822", &OwnedValue::TimestampSec(253_402_300_799)).is_ok());
    assert!(format(ColumnType::TimestampSec, "builtin:rfc2822", &OwnedValue::TimestampSec(-62_167_219_200)).is_ok());
}

#[test]
fn formatting_uses_the_precision_of_the_unit() {
    use ColumnType::*;
    let f = |ty, spec: &str, v: OwnedValue| format(ty, spec, &v).unwrap();
    assert_eq!(f(TimestampSec, "", OwnedValue::TimestampSec(SECS)), "2026-11-21T10:15:30Z");
    assert_eq!(f(TimestampMs, "", OwnedValue::TimestampMs(SECS * 1000 + 5)), "2026-11-21T10:15:30.005Z");
    assert_eq!(f(TimestampUs, "", OwnedValue::TimestampUs(SECS * 1_000_000 + 5)), "2026-11-21T10:15:30.000005Z");
    assert_eq!(f(TimestampNs, "", OwnedValue::TimestampNs(SECS * 1_000_000_000 + 5)), "2026-11-21T10:15:30.000000005Z");
    assert_eq!(
        f(TimestampTz, "", OwnedValue::TimestampTz { millis: SECS * 1000 + 123, offset_minutes: 420 }),
        "2026-11-21T17:15:30.123+07:00"
    );
    assert_eq!(f(TimestampTz, "", OwnedValue::TimestampTz { millis: SECS * 1000, offset_minutes: 0 }), "2026-11-21T10:15:30.000+00:00");
    assert_eq!(f(TimestampSec, "", OwnedValue::TimestampSec(-1)), "1969-12-31T23:59:59Z");
    assert_eq!(f(TimestampMs, "", OwnedValue::TimestampMs(-1)), "1969-12-31T23:59:59.999Z");
    assert_eq!(f(TimestampSec, "builtin:rfc2822", OwnedValue::TimestampSec(SECS)), "Sat, 21 Nov 2026 10:15:30 +0000");
    assert_eq!(f(TimestampSec, "builtin:clf", OwnedValue::TimestampSec(SECS)), "21/Nov/2026:10:15:30 +0000");
    assert_eq!(
        f(TimestampTz, "builtin:clf", OwnedValue::TimestampTz { millis: SECS * 1000, offset_minutes: 420 }),
        "21/Nov/2026:17:15:30 +0700"
    );
    assert_eq!(f(TimestampSec, "strftime:%d.%m.%Y %H:%M", OwnedValue::TimestampSec(SECS)), "21.11.2026 10:15");
    assert_eq!(f(Date, "", OwnedValue::Date(20_778)), "2026-11-21");
    assert_eq!(f(Date, "strftime:%d/%m/%y", OwnedValue::Date(20_778)), "21/11/26");
    assert_eq!(f(TimeOfDay, "", OwnedValue::TimeOfDay(36_930_500_000_000)), "10:15:30.500000000");
    assert!(format(TimeOfDay, "", &OwnedValue::TimeOfDay(NANOS_PER_DAY)).is_err());
    assert!(format(TimestampMs, "", &OwnedValue::TimestampMs(i64::MAX)).is_err());
    assert!(matches!(format(TimestampMs, "", &OwnedValue::I64(1)), Err(Error::TypeMismatch { .. })));
}

proptest! {
    #[test]
    fn timestamps_round_trip_in_the_default_format(secs in -62_000_000_000i64..250_000_000_000, sub in 0u32..1_000_000_000, offset in -1439i16..=1439) {
        let ms = secs * 1000 + i64::from(sub / 1_000_000);
        for (ty, v) in [
            (ColumnType::TimestampSec, OwnedValue::TimestampSec(secs)),
            (ColumnType::TimestampMs, OwnedValue::TimestampMs(ms)),
            (ColumnType::TimestampUs, OwnedValue::TimestampUs(secs * 1_000_000 + i64::from(sub / 1000))),
            (ColumnType::TimestampTz, OwnedValue::TimestampTz { millis: ms, offset_minutes: offset }),
        ] {
            let text = format(ty, "", &v).unwrap();
            prop_assert_eq!(parse(ty, "", &text).unwrap(), v, "{}", text);
        }
    }

    #[test]
    fn nanoseconds_round_trip_in_their_range(secs in -9_000_000_000i64..9_000_000_000, sub in 0i64..1_000_000_000) {
        let v = OwnedValue::TimestampNs(secs * 1_000_000_000 + sub);
        let text = format(ColumnType::TimestampNs, "", &v).unwrap();
        prop_assert_eq!(parse(ColumnType::TimestampNs, "", &text).unwrap(), v);
    }

    #[test]
    fn whole_seconds_round_trip_in_every_timestamp_format(secs in 0i64..250_000_000_000) {
        let v = OwnedValue::TimestampSec(secs);
        for spec in ["", "builtin:rfc2822", "builtin:clf", "strftime:%Y-%m-%d %H:%M:%S %z", "strftime:%Y%m%d%H%M%S"] {
            let text = format(ColumnType::TimestampSec, spec, &v).unwrap();
            prop_assert_eq!(parse(ColumnType::TimestampSec, spec, &text).unwrap(), v.clone(), "{} / {}", spec, text);
        }
    }

    #[test]
    fn dates_and_times_of_day_round_trip(days in -719_162i32..2_932_896, nanos in 0u64..86_400_000_000_000) {
        let date = OwnedValue::Date(days);
        for spec in ["", "strftime:%Y/%m/%d"] {
            let text = format(ColumnType::Date, spec, &date).unwrap();
            prop_assert_eq!(parse(ColumnType::Date, spec, &text).unwrap(), date.clone());
        }
        let time = OwnedValue::TimeOfDay(nanos);
        let text = format(ColumnType::TimeOfDay, "", &time).unwrap();
        prop_assert_eq!(parse(ColumnType::TimeOfDay, "", &text).unwrap(), time);
    }
}
