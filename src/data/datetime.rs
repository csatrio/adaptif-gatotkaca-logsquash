//! Date and time text (DESIGN.md 6.2.2): parsing text into the values of date/time columns, and formatting them back.
//!
//! Every date/time column names its text format in the schema (`Column::text_format`):
//!
//! | spec | meaning |
//! |------|---------|
//! | `""` or `builtin:iso8601` | ISO-8601 / RFC-3339, for example `2026-11-21T10:15:30.123+07:00`, `2026-11-21 10:15:30`, `2026-11-21` |
//! | `builtin:rfc2822` | RFC-2822 / HTTP date, for example `Sat, 21 Nov 2026 10:15:30 +0700` (timestamps only) |
//! | `builtin:clf` | Common Log Format time, for example `21/Nov/2026:10:15:30 +0700` (timestamps only) |
//! | `strftime:<pattern>` | a chrono/strftime pattern; text with a UTC offset must use `%z` or `%:z` (`%Z`, a zone name, is skipped, not read: the text is taken as UTC whatever it says) |
//!
//! Rules: text without a UTC offset is read as UTC (a `TimestampTz` then gets offset 0). A value that does not parse, a
//! UTC offset with seconds, a leap second (`23:59:60`), and a value that does not fit the column's unit or range are
//! errors. Parsing never loses precision: text finer than the column's unit (for example milliseconds in a
//! `TimestampSec` column) is an error, so pick the unit that matches the data. Formatting writes as many fractional digits as the unit has
//! (seconds none, milliseconds 3, microseconds 6, nanoseconds 9); `rfc2822` and `clf` have no fractions, so they drop
//! them when formatting a finer unit.

use crate::error::{Error, Result};
use crate::helpers::chrono::format::{Item, StrftimeItems};
use crate::helpers::chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, TimeZone, Timelike};
use crate::types::{ColumnType, OwnedValue};
use std::fmt::Write;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: u64 = 86_400_000_000_000;
/// Days from 0001-01-01 (day 1 of the common era) to 1970-01-01.
const DAYS_FROM_CE_TO_EPOCH: i64 = 719_163;
const CLF: &str = "%d/%b/%Y:%H:%M:%S %z";

/// A parsed `text_format` spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextFormat {
    /// ISO-8601 / RFC-3339.
    Iso8601,
    /// RFC-2822 / HTTP date.
    Rfc2822,
    /// Common Log Format time.
    Clf,
    /// A strftime pattern.
    Strftime(String),
}

impl TextFormat {
    /// Parses a spec such as `builtin:clf` or `strftime:%d.%m.%Y`. The empty spec is ISO-8601.
    pub fn parse(spec: &str) -> Result<Self> {
        match spec {
            "" | "builtin:iso8601" => Ok(TextFormat::Iso8601),
            "builtin:rfc2822" => Ok(TextFormat::Rfc2822),
            "builtin:clf" => Ok(TextFormat::Clf),
            _ => match spec.strip_prefix("strftime:") {
                Some(pattern) if !pattern.is_empty() && !StrftimeItems::new(pattern).any(|i| matches!(i, Item::Error)) => {
                    Ok(TextFormat::Strftime(pattern.to_owned()))
                }
                Some(_) => Err(Error::InvalidSchema("invalid strftime pattern")),
                None => Err(Error::InvalidSchema("unknown text format")),
            },
        }
    }
}

/// Checks that `spec` is a valid text format for a column of type `ty` (used when a schema is built).
pub(crate) fn validate(ty: ColumnType, spec: &str) -> Result<()> {
    let format = TextFormat::parse(spec)?;
    if matches!(format, TextFormat::Rfc2822 | TextFormat::Clf) && matches!(ty, ColumnType::Date | ColumnType::TimeOfDay) {
        return Err(Error::InvalidSchema("rfc2822 and clf are only for timestamp columns"));
    }
    Ok(())
}

fn fail(reason: impl Into<String>) -> Error {
    Error::DateParse { column: String::new(), reason: reason.into() }
}

fn utc_naive(naive: NaiveDateTime) -> DateTime<FixedOffset> {
    FixedOffset::east_opt(0).expect("zero offset").from_utc_datetime(&naive)
}

fn midnight(date: NaiveDate) -> NaiveDateTime {
    date.and_hms_opt(0, 0, 0).expect("midnight exists")
}

fn parse_iso(text: &str) -> Result<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(dt);
    }
    for pattern in ["%Y-%m-%d %H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f%z"] {
        if let Ok(dt) = DateTime::parse_from_str(text, pattern) {
            return Ok(dt);
        }
    }
    // `Z` last: `parse_from_rfc3339` does not read the sign of a year outside 0 to 9999 (`-0001-01-01T00:00:00Z`), which
    // formatting writes, and the offset patterns above do not read a `Z`.
    for pattern in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S%.fZ"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, pattern) {
            return Ok(utc_naive(naive));
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").map(|d| utc_naive(midnight(d))).map_err(|_| fail("not an ISO-8601 / RFC-3339 date or time"))
}

/// The digits that `pattern` writes after the seconds, if it is a count of seconds since 1970 alone (`%s`, `Some(0)`)
/// or with a fraction (`%s%.f`: `None` for as many as needed; `%s%.3f`, `%s%.6f`, `%s%.9f`).
fn epoch_pattern(pattern: &str) -> Option<Option<usize>> {
    match pattern.strip_prefix("%s")? {
        "" => Some(Some(0)),
        "%.f" => Some(None),
        "%.3f" => Some(Some(3)),
        "%.6f" => Some(Some(6)),
        "%.9f" => Some(Some(9)),
        _ => None,
    }
}

/// Reads a count of seconds with a sign, `-1.5` for a second and a half before 1970, for a pattern of
/// [`epoch_pattern`]. chrono's `%s` reads no sign at all.
fn parse_signed_epoch(pattern: &str, text: &str) -> Option<DateTime<FixedOffset>> {
    let digits = epoch_pattern(pattern)?;
    let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
    let all_digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let negative = whole.starts_with('-');
    if !all_digits(whole.strip_prefix(['-', '+'])?) || !all_digits(fraction) || (digits == Some(0) && text.contains('.')) {
        return None;
    }
    // with its sign, so that the lowest count is read too
    let secs = whole.parse::<i64>().ok()?;
    // nine digits (more are refused before, as finer than a nanosecond)
    let nanos = fraction.bytes().chain(std::iter::repeat(b'0')).take(9).fold(0u32, |n, b| n * 10 + u32::from(b - b'0'));
    // an instant is whole seconds rounded down and a fraction that counts up
    let (secs, nanos) = if nanos == 0 || !negative { (secs, nanos) } else { (secs.checked_sub(1)?, 1_000_000_000 - nanos) };
    DateTime::from_timestamp(secs, nanos).map(|dt| utc_naive(dt.naive_utc()))
}

/// Writes an instant before 1970 that is not a whole second for a pattern of [`epoch_pattern`] with a fraction. chrono
/// writes the seconds rounded down and the fraction counting up from there: `-1.999` for a millisecond before 1970.
fn format_negative_epoch(pattern: &str, dt: &DateTime<FixedOffset>) -> Option<String> {
    let digits = epoch_pattern(pattern)?;
    if dt.timestamp() >= 0 || dt.timestamp_subsec_nanos() == 0 || digits == Some(0) {
        return None;
    }
    let before = -(i128::from(dt.timestamp()) * i128::from(NANOS_PER_SEC) + i128::from(dt.timestamp_subsec_nanos()));
    let (whole, nanos) = (before / i128::from(NANOS_PER_SEC), (before % i128::from(NANOS_PER_SEC)) as u32);
    // `%.f` writes 3, 6 or 9 digits, as many as the value needs
    let digits = digits.unwrap_or(if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    });
    let fraction = format!("{nanos:09}");
    Some(format!("-{whole}.{}", &fraction[..digits]))
}

fn parse_pattern(pattern: &str, text: &str) -> Result<DateTime<FixedOffset>> {
    if let Some(dt) = parse_signed_epoch(pattern, text) {
        return Ok(dt);
    }
    if let Ok(dt) = DateTime::parse_from_str(text, pattern) {
        return Ok(dt);
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(text, pattern) {
        return Ok(utc_naive(naive));
    }
    NaiveDate::parse_from_str(text, pattern)
        .map(|d| utc_naive(midnight(d)))
        .map_err(|_| fail(format!("does not match the pattern {pattern:?}")))
}

fn parse_datetime(format: &TextFormat, text: &str) -> Result<DateTime<FixedOffset>> {
    let dt = match format {
        TextFormat::Iso8601 => parse_iso(text)?,
        TextFormat::Rfc2822 => DateTime::parse_from_rfc2822(text).map_err(|_| fail("not an RFC-2822 date"))?,
        TextFormat::Clf => DateTime::parse_from_str(text, CLF).map_err(|_| fail("not a Common Log Format time"))?,
        TextFormat::Strftime(pattern) => parse_pattern(pattern, text)?,
    };
    if dt.nanosecond() >= 1_000_000_000 {
        return Err(fail("leap seconds are not supported"));
    }
    if dt.offset().local_minus_utc() % 60 != 0 {
        return Err(fail("a UTC offset with seconds is not supported"));
    }
    Ok(dt)
}

fn parse_time(format: &TextFormat, text: &str) -> Result<NaiveTime> {
    let time = match format {
        TextFormat::Strftime(pattern) => {
            NaiveTime::parse_from_str(text, pattern).map_err(|_| fail(format!("does not match the pattern {pattern:?}")))?
        }
        _ => NaiveTime::parse_from_str(text, "%H:%M:%S%.f")
            .or_else(|_| NaiveTime::parse_from_str(text, "%H:%M"))
            .map_err(|_| fail("not a time of day (HH:MM:SS[.fraction])"))?,
    };
    if time.nanosecond() >= 1_000_000_000 {
        return Err(fail("leap seconds are not supported"));
    }
    Ok(time)
}

fn parse_date(format: &TextFormat, text: &str) -> Result<NaiveDate> {
    match format {
        TextFormat::Strftime(pattern) => {
            NaiveDate::parse_from_str(text, pattern).map_err(|_| fail(format!("does not match the pattern {pattern:?}")))
        }
        _ => NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| fail("not a date (YYYY-MM-DD)")),
    }
}

/// Whether `text` has a point followed by more than nine digits: a fraction finer than a nanosecond. chrono reads only the
/// first nine digits of a fraction and skips the rest without an error, so the check for text finer than the column's
/// unit cannot see them (`...:30.0000000001` would store as exactly `:30`). Only a format that can hold a fraction is
/// asked: a pattern with no `f` (`%.f`, `%f`, `%3f`) has none, and a point before `%s` is a literal one.
///
/// A pattern may also have a literal point before fields of digits (`%Y.%m%d%H%M%S%.3f`). The two are told apart by
/// reading the text again with other digits after the ninth, all `0` and all `1`: a fraction reads as the same instant
/// both times, since chrono skips those digits, and fields of digits cannot read as the same value from both.
fn finer_than_a_nanosecond(format: &TextFormat, text: &str) -> bool {
    let pattern = match format {
        TextFormat::Iso8601 => None,
        TextFormat::Rfc2822 | TextFormat::Clf => return false,
        // `%+` is ISO-8601 with a fraction and has no `f`
        TextFormat::Strftime(pattern) if !pattern.contains('f') && !pattern.contains("%+") => return false,
        TextFormat::Strftime(pattern) => Some(pattern),
    };
    let read = |pattern: &str, text: &str| (parse_pattern(pattern, text).ok(), NaiveTime::parse_from_str(text, pattern).ok());
    text.match_indices('.').any(|(at, _)| {
        let digits = text.as_bytes()[at + 1..].iter().take_while(|b| b.is_ascii_digit()).count();
        digits > 9
            && pattern.is_none_or(|pattern| {
                let with = |digit: &str| [&text[..at + 10], &digit.repeat(digits - 9), &text[at + 1 + digits..]].concat();
                let whole = read(pattern, text);
                whole != (None, None) && whole == read(pattern, &with("0")) && whole == read(pattern, &with("1"))
            })
    })
}

/// Parses `text` as a value of the date/time column type `ty` using the column's `spec`.
pub fn parse(ty: ColumnType, spec: &str, text: &str) -> Result<OwnedValue> {
    let format = TextFormat::parse(spec)?;
    if !matches!(ty, ColumnType::Date) && finer_than_a_nanosecond(&format, text) {
        return Err(fail("finer than a nanosecond"));
    }
    let exact = |value: Option<i64>| value.ok_or_else(|| fail("outside the range of the column"));
    match ty {
        ColumnType::Date => {
            let days = parse_date(&format, text)?.num_days_from_ce() as i64 - DAYS_FROM_CE_TO_EPOCH;
            Ok(OwnedValue::Date(i32::try_from(days).map_err(|_| fail("outside the range of the column"))?))
        }
        ColumnType::TimeOfDay => {
            let time = parse_time(&format, text)?;
            Ok(OwnedValue::TimeOfDay(u64::from(time.num_seconds_from_midnight()) * 1_000_000_000 + u64::from(time.nanosecond())))
        }
        ColumnType::TimestampSec
        | ColumnType::TimestampMs
        | ColumnType::TimestampUs
        | ColumnType::TimestampNs
        | ColumnType::TimestampTz => {
            let dt = parse_datetime(&format, text)?;
            let (secs, nanos) = (dt.timestamp(), i64::from(dt.timestamp_subsec_nanos()));
            // `unit` is how many nanoseconds one count of the column is worth; finer text is rejected, not rounded.
            let unit_count = |unit: i64| -> Result<i64> {
                if nanos % unit != 0 {
                    return Err(fail("finer than the precision of the column"));
                }
                // in 128 bits: `secs` is rounded down, so for the first second of an i64 of nanoseconds the product alone
                // is below the range and the count is not
                exact(i64::try_from(i128::from(secs) * i128::from(NANOS_PER_SEC / unit) + i128::from(nanos / unit)).ok())
            };
            Ok(match ty {
                ColumnType::TimestampSec => OwnedValue::TimestampSec(unit_count(NANOS_PER_SEC)?),
                ColumnType::TimestampMs => OwnedValue::TimestampMs(unit_count(1_000_000)?),
                ColumnType::TimestampUs => OwnedValue::TimestampUs(unit_count(1_000)?),
                ColumnType::TimestampNs => OwnedValue::TimestampNs(unit_count(1)?),
                _ => {
                    OwnedValue::TimestampTz { millis: unit_count(1_000_000)?, offset_minutes: (dt.offset().local_minus_utc() / 60) as i16 }
                }
            })
        }
        _ => Err(Error::InvalidSchema("only date and time columns have a text format")),
    }
}

fn write_with(shown: impl std::fmt::Display) -> Result<String> {
    let mut out = String::new();
    write!(out, "{shown}").map_err(|_| fail("the value cannot be formatted with this pattern"))?;
    Ok(out)
}

/// The instant of a timestamp value split into whole seconds and nanoseconds.
fn split(count: i64, per_second: i64) -> (i64, u32) {
    (count.div_euclid(per_second), (count.rem_euclid(per_second) * (NANOS_PER_SEC / per_second)) as u32)
}

fn format_instant(format: &TextFormat, dt: &DateTime<FixedOffset>, utc: bool, digits: SecondsFormat) -> Result<String> {
    Ok(match format {
        TextFormat::Iso8601 => dt.to_rfc3339_opts(digits, utc),
        // `to_rfc2822` panics on a year outside 0 to 9999, which any i64 timestamp column can hold
        TextFormat::Rfc2822 if !(0..=9999).contains(&dt.year()) => return Err(fail("the year cannot be written in RFC 2822")),
        TextFormat::Rfc2822 => dt.to_rfc2822(),
        TextFormat::Clf => write_with(dt.format(CLF))?,
        TextFormat::Strftime(pattern) => match format_negative_epoch(pattern, dt) {
            Some(text) => text,
            None => write_with(dt.format(pattern))?,
        },
    })
}

/// Formats a non-null value of the date/time column type `ty` using the column's `spec`.
pub fn format(ty: ColumnType, spec: &str, value: &OwnedValue) -> Result<String> {
    let format = TextFormat::parse(spec)?;
    let out_of_range = || fail("outside the range that can be formatted");
    let timestamp = |count: i64, per_second: i64, offset_minutes: i16, digits: SecondsFormat, utc: bool| -> Result<String> {
        let (secs, nanos) = split(count, per_second);
        let offset = FixedOffset::east_opt(i32::from(offset_minutes) * 60).ok_or_else(out_of_range)?;
        let dt = offset.timestamp_opt(secs, nanos).single().ok_or_else(out_of_range)?;
        // chrono checks the instant and panics when it writes a local time outside its range
        dt.naive_utc().checked_add_offset(offset).ok_or_else(out_of_range)?;
        format_instant(&format, &dt, utc, digits)
    };
    match (ty, value) {
        (ColumnType::TimestampSec, OwnedValue::TimestampSec(v)) => timestamp(*v, 1, 0, SecondsFormat::Secs, true),
        (ColumnType::TimestampMs, OwnedValue::TimestampMs(v)) => timestamp(*v, 1_000, 0, SecondsFormat::Millis, true),
        (ColumnType::TimestampUs, OwnedValue::TimestampUs(v)) => timestamp(*v, 1_000_000, 0, SecondsFormat::Micros, true),
        (ColumnType::TimestampNs, OwnedValue::TimestampNs(v)) => timestamp(*v, NANOS_PER_SEC, 0, SecondsFormat::Nanos, true),
        (ColumnType::TimestampTz, OwnedValue::TimestampTz { millis, offset_minutes }) => {
            timestamp(*millis, 1_000, *offset_minutes, SecondsFormat::Millis, false)
        }
        (ColumnType::Date, OwnedValue::Date(days)) => {
            let days_ce = i32::try_from(i64::from(*days) + DAYS_FROM_CE_TO_EPOCH).map_err(|_| out_of_range())?;
            let date = NaiveDate::from_num_days_from_ce_opt(days_ce).ok_or_else(out_of_range)?;
            match &format {
                TextFormat::Strftime(pattern) => write_with(date.format(pattern)),
                _ => write_with(date.format("%Y-%m-%d")),
            }
        }
        (ColumnType::TimeOfDay, OwnedValue::TimeOfDay(nanos)) => {
            if *nanos >= NANOS_PER_DAY {
                return Err(out_of_range());
            }
            let secs = (*nanos / 1_000_000_000) as u32;
            let time = NaiveTime::from_num_seconds_from_midnight_opt(secs, (*nanos % 1_000_000_000) as u32).ok_or_else(out_of_range)?;
            match &format {
                TextFormat::Strftime(pattern) => write_with(time.format(pattern)),
                _ => write_with(time.format("%H:%M:%S%.9f")),
            }
        }
        _ => Err(Error::TypeMismatch { column: String::new() }),
    }
}
