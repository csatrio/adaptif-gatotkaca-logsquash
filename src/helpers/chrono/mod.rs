// Copied from chrono 0.4.46, Copyright (c) 2014--2026 Kang Seonghoon and contributors, MIT OR Apache-2.0.
// Modified: see VENDORED.md in this folder.

macro_rules! try_opt {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return None,
        }
    };
}

mod time_delta;

pub use time_delta::TimeDelta;


mod date;

mod datetime;
pub use datetime::DateTime;

pub mod format;
pub use format::SecondsFormat;

pub mod naive;

pub use naive::{NaiveDate, NaiveDateTime, NaiveTime};
pub use naive::IsoWeek;

pub mod offset;

pub use offset::MappedLocalTime;

pub use offset::{FixedOffset, TimeZone};

mod weekday;

pub use weekday::Weekday;

mod month;


mod traits;
pub use traits::{Datelike, Timelike};

