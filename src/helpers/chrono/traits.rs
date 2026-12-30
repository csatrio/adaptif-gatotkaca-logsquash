// Copied from chrono 0.4.46, Copyright (c) 2014--2026 Kang Seonghoon and contributors, MIT OR Apache-2.0.
// Modified: see VENDORED.md in this folder.

use crate::helpers::chrono::{IsoWeek, Weekday};

pub trait Datelike: Sized {
    fn year(&self) -> i32;

    #[inline]
    fn quarter(&self) -> u32 {
        (self.month() - 1).div_euclid(3) + 1
    }

    fn month(&self) -> u32;

    fn month0(&self) -> u32;

    fn day(&self) -> u32;

    fn ordinal(&self) -> u32;

    fn weekday(&self) -> Weekday;

    fn iso_week(&self) -> IsoWeek;

    fn with_ordinal(&self, ordinal: u32) -> Option<Self>;

}

pub trait Timelike: Sized {
    fn hour(&self) -> u32;

    #[inline]
    fn hour12(&self) -> (bool, u32) {
        let hour = self.hour();
        let mut hour12 = hour % 12;
        if hour12 == 0 {
            hour12 = 12;
        }
        (hour >= 12, hour12)
    }

    fn minute(&self) -> u32;

    fn second(&self) -> u32;

    fn nanosecond(&self) -> u32;

}
