//! Timestamps with a UTC offset, to microsecond precision.

use std::cmp::Ordering;

use crate::pattern::re;

const DAY: i64 = 86_400;

/// Compared by instant; the offset only affects formatting.
#[derive(Clone, Copy, Debug)]
pub struct Stamp {
    micros: i64,
    offset: i64,
}

impl Ord for Stamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.micros.cmp(&other.micros)
    }
}

impl PartialOrd for Stamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Stamp {
    fn eq(&self, other: &Self) -> bool {
        self.micros == other.micros
    }
}

impl Eq for Stamp {}

/// Days since 1970-01-01 in the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    // Counting years from March puts the leap day last.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + year * 365 + year / 4 - year / 100 + day_of_year - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day = days.rem_euclid(146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day_of_year = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    (year + era * 400 + i64::from(month <= 2), month, day)
}

impl Stamp {
    /// Parse an RFC 3339 time; one without an offset is not usable.
    pub fn parse(text: &str) -> Option<Self> {
        let parts = re!(
            r"\A([0-9]{4})-([0-9]{2})-([0-9]{2})[Tt ]([0-9]{2}):([0-9]{2}):([0-9]{2})(?:[.,]([0-9]+))?(?:[Zz]|([+-])([0-9]{2}):?([0-9]{2}))\z"
        )
        .captures(text)?;
        let part = |group: usize| parts[group].parse::<i64>().unwrap_or(0);
        let (year, month, day) = (part(1), part(2), part(3));
        let (hour, minute, second) = (part(4), part(5), part(6));
        let days = days_from_civil(year, month, day);
        if civil_from_days(days) != (year, month, day)
            || hour > 23
            || minute > 59
            || second > 59
            || part(9) > 23
            || part(10) > 59
        {
            return None;
        }
        let fraction: String = parts[7].chars().chain("000000".chars()).take(6).collect();
        let sign = if &parts[8] == "-" { -1 } else { 1 };
        let offset = sign * (part(9) * 3600 + part(10) * 60);
        let seconds = days * DAY + hour * 3600 + minute * 60 + second - offset;
        Some(Stamp {
            micros: seconds * 1_000_000 + fraction.parse::<i64>().ok()?,
            offset,
        })
    }

    /// A time in UTC, from microseconds since 1970.
    pub fn from_micros(micros: i64) -> Self {
        Self { micros, offset: 0 }
    }

    pub fn micros_since(self, earlier: Stamp) -> i64 {
        self.micros - earlier.micros
    }

    pub fn iso_format(self) -> String {
        let local = self.micros + self.offset * 1_000_000;
        let (seconds, micros) = (local.div_euclid(1_000_000), local.rem_euclid(1_000_000));
        let (year, month, day) = civil_from_days(seconds.div_euclid(DAY));
        let time = seconds.rem_euclid(DAY);
        let mut text = format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
            time / 3600,
            time / 60 % 60,
            time % 60
        );
        if micros > 0 {
            text += &format!(".{micros:06}");
        }
        let sign = if self.offset < 0 { '-' } else { '+' };
        let offset = self.offset.abs();
        text + &format!("{sign}{:02}:{:02}", offset / 3600, offset / 60 % 60)
    }
}
