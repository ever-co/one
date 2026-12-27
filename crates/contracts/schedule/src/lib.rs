//! `ever-one-schedule-api`: when a schedule fires (spec 082; spec 040 plan section 2).
//!
//! A schedule is a cron expression and an IANA time zone (UTC when none is given). This crate
//! parses the expression, answers the first time it fires after a given instant, lists the times
//! it fires in a span, and names an occurrence (`<job>:<RFC 3339 UTC>`). It is pure: an instant
//! in, an instant out; nothing here reads a clock.
//!
//! # The grammar
//!
//! Five fields separated by spaces: minute (0-59), hour (0-23), day of month (1-31), month (1-12
//! or `JAN`-`DEC`) and day of week (0-6 or `SUN`-`SAT`; 0 is Sunday). A field is a list (`1,15`)
//! of items; an item is `*`, a value or a range from low to high (`9-17`), and `*` or a range may
//! take a step (`*/15`, `0-30/10`); a step larger than its range names the range's first value.
//! Names are any case. Instead of the five fields, one of `@yearly`, `@monthly`, `@weekly`,
//! `@daily` and `@hourly`.
//!
//! A day field is unrestricted when one of its items is `*` with no step or a step of 1; `*/n`
//! with n over 1 restricts it, as a range does. When the day of month and the day of week are both
//! restricted, a day matching either fires (`0 0 */2 * FRI`: odd days and Fridays); otherwise a
//! day must match both.
//!
//! An expression this grammar accepts means what it means in the reference grammar spec 040
//! (decision 4) names; it refuses some that one accepts, never the other way round. Refused, with
//! the field and the part named ([`CronError`]): a seconds or a years field, `L`, `W`, `#`, `?`,
//! `+`, any other nickname, a nickname in capitals or with spaces around it, a step after a single
//! value, a value out of range (a day of week of 7
//! among them), a range from high to low, a step of 0 or over 2^63 − 1, an empty item, and a day of
//! month that never falls in the months named.
//!
//! # Changes of the clock
//!
//! A schedule is **fixed** when its minute and hour fields are single values or lists of them
//! (`30 2 * * *`, `0 9,17 * * 1-5`); every other schedule is an **interval** (`*/15 * * * *`,
//! `0 * * * *`, `0 9-17 * * *`). So a list and a range of the same hours differ on the day the
//! clock goes back: `0 1,2 * * *` fires 01:00 once, `0 1-2 * * *` twice.
//!
//! - A fixed time fires exactly once on each day it names. When the clock skips it (spring
//!   forward), it fires at the first instant after the skip; when the clock repeats it (fall
//!   back), it fires on its first pass only. A skipped time moved onto the instant of another
//!   fire (`15,45 2 * * *`, or `0 2,3 * * *`) fires once with it: one fire per instant.
//! - An interval fires at every instant whose wall-clock time it names, so it follows real time: a
//!   time the clock skips does not exist and does not fire, and a time the clock repeats fires on
//!   both passes. Every N minutes and every hour stay N minutes and an hour apart across both
//!   changes; a step of hours larger than one keeps its wall-clock hours, so the one interval that
//!   spans a change is an hour longer or shorter.
//! - In UTC, and in a zone that no longer changes its clock, neither case arises.
//!
//! A schedule that does not fire within five years of the given instant answers `None`.

use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, MappedLocalTime, NaiveDate, NaiveDateTime, TimeDelta, TimeZone};
use chrono_tz::Tz;
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

/// How far before the given instant, in wall-clock time, times are looked at, and how far past
/// the first fire found the search goes on: wider than any change of the clock.
const MARGIN_HOURS: i64 = 3;

/// How many days ahead a fire is looked for: five years.
const HORIZON_DAYS: u32 = 5 * 366;

/// The longest expression accepted.
pub const MAX_LEN: usize = 120;

/// Why a schedule or a time zone is refused: the field, the part of it, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronError {
    /// `minute`, `hour`, `day of month`, `month`, `day of week`; `schedule` for the expression as
    /// a whole; `timezone` for the zone.
    pub field: &'static str,
    /// The part refused, as written.
    pub part: String,
    /// Why, for a person.
    pub reason: String,
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: `{}` {}", self.field, self.part, self.reason)
    }
}

impl std::error::Error for CronError {}

fn refuse(field: &'static str, part: &str, reason: impl Into<String>) -> CronError {
    CronError {
        field,
        part: part.to_owned(),
        reason: reason.into(),
    }
}

/// An IANA time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zone(Tz);

impl Zone {
    /// UTC: no change of the clock.
    pub const UTC: Self = Self(Tz::UTC);

    /// The zone called `name` (`Europe/Berlin`, `UTC`).
    ///
    /// # Errors
    /// A name the time-zone database does not have (`timezone`).
    pub fn parse(name: &str) -> Result<Self, CronError> {
        Tz::from_str(name).map(Self).map_err(|_| {
            refuse(
                "timezone",
                name,
                "is not an IANA time zone name (for example Europe/Berlin, or UTC)",
            )
        })
    }

    /// Its IANA name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.0.name()
    }
}

/// One field of the grammar.
struct Field {
    name: &'static str,
    min: u32,
    max: u32,
    /// The names of `min`, `min + 1`, …
    names: &'static [&'static str],
    names_are: &'static str,
}

const MINUTE: Field = Field {
    name: "minute",
    min: 0,
    max: 59,
    names: &[],
    names_are: "",
};
const HOUR: Field = Field {
    name: "hour",
    min: 0,
    max: 23,
    names: &[],
    names_are: "",
};
const DAY: Field = Field {
    name: "day of month",
    min: 1,
    max: 31,
    names: &[],
    names_are: "",
};
const MONTH: Field = Field {
    name: "month",
    min: 1,
    max: 12,
    names: &[
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ],
    names_are: " or a month name (JAN-DEC)",
};
const WEEKDAY: Field = Field {
    name: "day of week",
    min: 0,
    max: 6,
    names: &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"],
    names_are: " or a day name (SUN-SAT)",
};

/// The largest step read, as the reference grammar reads one (a signed 64-bit number).
const MAX_STEP: u64 = i64::MAX.unsigned_abs();

/// A field read: the values it names, whether every item is a single value, whether it is
/// unrestricted (an item `*` with no step or a step of 1).
struct Read {
    bits: u64,
    single: bool,
    star: bool,
}

/// The syntax other cron dialects have and this grammar does not.
const NOT_HERE: &[(char, &str)] = &[
    (
        '#',
        "uses `#` (the nth weekday of a month), which is not supported",
    ),
    ('?', "uses `?`, which is not supported; write `*`"),
    ('+', "uses `+`, which is not supported"),
];

fn read_field(field: &Field, text: &str) -> Result<Read, CronError> {
    let mut bits = 0_u64;
    let mut single = true;
    let mut star = false;
    for item in text.split(',') {
        if item.is_empty() {
            return Err(refuse(field.name, text, "has an empty item in its list"));
        }
        if let Some((_, why)) = NOT_HERE.iter().find(|(c, _)| item.contains(*c)) {
            return Err(refuse(field.name, item, *why));
        }
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => (range, Some(step)),
            None => (item, None),
        };
        let (low, high) = if range == "*" {
            (field.min, field.max)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(field, a, item)?, value(field, b, item)?)
        } else {
            let v = value(field, range, item)?;
            if step.is_some() {
                return Err(refuse(
                    field.name,
                    item,
                    "has a step after a single value; write a range before the step (`a-b/n`)",
                ));
            }
            (v, v)
        };
        if low > high {
            return Err(refuse(
                field.name,
                item,
                "runs from high to low; write the low value first",
            ));
        }
        let step = match step {
            None => 1,
            Some(s) if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) => {
                return Err(refuse(
                    field.name,
                    item,
                    "has a step that is not a whole number",
                ));
            }
            Some(s) => match s.parse::<u64>() {
                Ok(0) => return Err(refuse(field.name, item, "has a step of 0")),
                Ok(n) if n <= MAX_STEP => n,
                _ => {
                    return Err(refuse(
                        field.name,
                        item,
                        format!("has a step that is too large (at most {MAX_STEP})"),
                    ));
                }
            },
        };
        if low != high || step != 1 {
            single = false;
        }
        // `*` and `*/1` leave the field unrestricted; `*/n` restricts it as a range does.
        if range == "*" && step == 1 {
            star = true;
        }
        let mut v = u64::from(low);
        while v <= u64::from(high) {
            bits |= 1 << v;
            // A step past the range ends it (and cannot wrap round to a value before it).
            match v.checked_add(step) {
                Some(next) => v = next,
                None => break,
            }
        }
    }
    Ok(Read { bits, single, star })
}

/// One value of `item`: a number in the field's range or a name.
fn value(field: &Field, text: &str, item: &str) -> Result<u32, CronError> {
    if let Ok(n) = text.parse::<u32>() {
        if n < field.min || n > field.max {
            return Err(refuse(
                field.name,
                item,
                format!("names {n}, outside {}-{}", field.min, field.max),
            ));
        }
        return Ok(n);
    }
    let upper = text.to_ascii_uppercase();
    if let Some(i) = field.names.iter().position(|n| *n == upper) {
        return Ok(field.min + u32::try_from(i).unwrap_or(0));
    }
    let why = if upper.ends_with('W') {
        "uses `W` (the nearest weekday), which is not supported".to_owned()
    } else if upper.contains('L') {
        "uses `L` (the last day), which is not supported".to_owned()
    } else {
        format!("has `{text}`, which is not a number{}", field.names_are)
    };
    Err(refuse(field.name, item, why))
}

/// The days in `month` at most (February has 29 in a leap year).
const fn longest(month: u32) -> u32 {
    match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The values set in `bits`, low to high.
fn values(bits: u64) -> impl Iterator<Item = u32> {
    (0..64_u32).filter(move |i| bits & (1 << i) != 0)
}

/// A parsed schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    text: String,
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    any_day: bool,
    any_weekday: bool,
    fixed: bool,
}

impl FromStr for Cron {
    type Err = CronError;

    fn from_str(text: &str) -> Result<Self, CronError> {
        Self::parse(text)
    }
}

impl Cron {
    /// Reads `text`.
    ///
    /// # Errors
    /// Anything the grammar does not have, naming the field and the part (module documentation).
    pub fn parse(text: &str) -> Result<Self, CronError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(refuse(
                "schedule",
                text,
                "is empty; write five fields: minute, hour, day of month, month, day of week",
            ));
        }
        if trimmed.len() > MAX_LEN {
            return Err(refuse(
                "schedule",
                trimmed,
                format!("is longer than {MAX_LEN} characters"),
            ));
        }
        // A nickname is read exactly as written: lower case, nothing around it (as the reference
        // grammar reads one).
        let expanded = match trimmed.strip_prefix('@') {
            Some(_) if trimmed != text => {
                return Err(refuse(
                    "schedule",
                    trimmed,
                    "is a nickname with spaces around it; write the nickname alone, such as @daily",
                ));
            }
            Some(name) => match name {
                "yearly" => "0 0 1 1 *",
                "monthly" => "0 0 1 * *",
                "weekly" => "0 0 * * 0",
                "daily" => "0 0 * * *",
                "hourly" => "0 * * * *",
                _ => {
                    return Err(refuse(
                        "schedule",
                        trimmed,
                        "is not a nickname this grammar has; write five fields, or @yearly, @monthly, @weekly, @daily or @hourly, in lower case",
                    ));
                }
            },
            None => trimmed,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            let why = if matches!(fields.len(), 6 | 7) {
                format!(
                    "has {} fields: a seconds or a years field is not supported; write five (minute, hour, day of month, month, day of week)",
                    fields.len()
                )
            } else {
                format!(
                    "has {} fields; write five: minute, hour, day of month, month, day of week",
                    fields.len()
                )
            };
            return Err(refuse("schedule", trimmed, why));
        };
        let minutes = read_field(&MINUTE, minute)?;
        let hours = read_field(&HOUR, hour)?;
        let days = read_field(&DAY, day)?;
        let months = read_field(&MONTH, month)?;
        let weekdays = read_field(&WEEKDAY, weekday)?;
        let cron = Self {
            text: trimmed.to_owned(),
            minutes: minutes.bits,
            hours: hours.bits,
            days: days.bits,
            months: months.bits,
            weekdays: weekdays.bits,
            any_day: days.star,
            any_weekday: weekdays.star,
            fixed: minutes.single && hours.single,
        };
        // Only the day of month decides when the day of week is `*`: it must fall in a month.
        if !cron.any_day
            && cron.any_weekday
            && !values(cron.months).any(|m| values(cron.days).any(|d| d <= longest(m)))
        {
            return Err(refuse(
                "day of month",
                day,
                "never falls in the months the schedule names",
            ));
        }
        Ok(cron)
    }

    /// The expression as written (trimmed).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether it is fixed (its minute and hour fields name single times) rather than an
    /// interval: what a change of the clock does to it (module documentation).
    #[must_use]
    pub const fn is_fixed(&self) -> bool {
        self.fixed
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        if self.months & (1 << date.month()) == 0 {
            return false;
        }
        let day = self.days & (1 << date.day()) != 0;
        let weekday = self.weekdays & (1 << date.weekday().num_days_from_sunday()) != 0;
        if self.any_day || self.any_weekday {
            day && weekday
        } else {
            day || weekday
        }
    }

    /// The instants a wall-clock time it names fires at in `tz`: once, or for an interval on
    /// both passes of a repeated time; a skipped time fires at the first instant after the skip
    /// when the schedule is fixed, and not at all when it is an interval.
    fn instants(&self, tz: Tz, at: NaiveDateTime) -> [Option<i64>; 2] {
        match tz.from_local_datetime(&at) {
            MappedLocalTime::Single(t) => [Some(t.timestamp()), None],
            MappedLocalTime::Ambiguous(a, b) => {
                let (first, second) = if a <= b { (a, b) } else { (b, a) };
                [
                    Some(first.timestamp()),
                    (!self.fixed).then(|| second.timestamp()),
                ]
            }
            MappedLocalTime::None => [if self.fixed { gap_end(tz, at) } else { None }, None],
        }
    }

    /// The first time it fires after `after`, in `zone`; `None` when it does not within five
    /// years.
    #[must_use]
    pub fn next_after(&self, after: OffsetDateTime, zone: Zone) -> Option<OffsetDateTime> {
        let tz = zone.0;
        let after_ts = after.unix_timestamp();
        let local = tz.timestamp_opt(after_ts, 0).single()?.naive_local();
        let margin = TimeDelta::hours(MARGIN_HOURS);
        let floor = local - margin;
        let mut best: Option<i64> = None;
        // Past this wall-clock time no time can fire before the best found.
        let mut until: Option<NaiveDateTime> = None;
        let mut day = floor.date();
        for _ in 0..HORIZON_DAYS {
            if until.is_some_and(|u| day > u.date()) {
                break;
            }
            if self.day_matches(day) {
                'day: for hour in values(self.hours) {
                    for minute in values(self.minutes) {
                        let Some(at) = day.and_hms_opt(hour, minute, 0) else {
                            continue;
                        };
                        if at < floor {
                            continue;
                        }
                        if until.is_some_and(|u| at > u) {
                            break 'day;
                        }
                        for fire in self.instants(tz, at).into_iter().flatten() {
                            if fire > after_ts && best.is_none_or(|b| fire < b) {
                                best = Some(fire);
                                until = tz
                                    .timestamp_opt(fire, 0)
                                    .single()
                                    .map(|t| t.naive_local() + margin);
                            }
                        }
                    }
                }
            }
            day = day.succ_opt()?;
        }
        best.and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok())
    }

    /// The times it fires after `after` and at or before `until`, in order, at most `limit`.
    #[must_use]
    pub fn occurrences(
        &self,
        after: OffsetDateTime,
        until: OffsetDateTime,
        zone: Zone,
        limit: usize,
    ) -> Vec<OffsetDateTime> {
        let mut out = Vec::new();
        let mut at = after;
        while out.len() < limit {
            match self.next_after(at, zone) {
                Some(next) if next <= until => {
                    out.push(next);
                    at = next;
                }
                _ => break,
            }
        }
        out
    }

    /// The latest time it fired at or before `at`, within five years: the time a schedule that
    /// was not looked at for a while (the service was down, or a pass ran out of its time) runs
    /// for.
    #[must_use]
    pub fn last_at_or_before(&self, at: OffsetDateTime, zone: Zone) -> Option<OffsetDateTime> {
        // The first fire after `t` is at or before `at` for every `t` before the answer and for
        // none from it on: a search over the seconds of the last five years finds the boundary.
        let bound = at.unix_timestamp();
        let fires_by = |t: i64| {
            OffsetDateTime::from_unix_timestamp(t)
                .ok()
                .and_then(|from| self.next_after(from, zone))
                .is_some_and(|next| next.unix_timestamp() <= bound)
        };
        let mut lo = bound - i64::from(HORIZON_DAYS) * 86_400;
        let mut hi = bound;
        if !fires_by(lo) {
            return None;
        }
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if fires_by(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        OffsetDateTime::from_unix_timestamp(lo)
            .ok()
            .and_then(|from| self.next_after(from, zone))
    }
}

/// The first instant after the clock's skip that leaves `at` out: the first second whose
/// wall-clock time in `tz` is later than `at`.
fn gap_end(tz: Tz, at: NaiveDateTime) -> Option<i64> {
    let span = MARGIN_HOURS * 3600;
    let mut lo = tz
        .from_local_datetime(&(at - TimeDelta::hours(MARGIN_HOURS)))
        .earliest()?
        .timestamp();
    let mut hi = lo + 2 * span;
    let later = |ts: i64| {
        tz.timestamp_opt(ts, 0)
            .single()
            .is_some_and(|t| t.naive_local() > at)
    };
    if later(lo) || !later(hi) {
        return None;
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if later(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(hi)
}

/// The occurrence key of `job` at `at`: `<job>:<RFC 3339 UTC, whole seconds>`.
#[must_use]
pub fn key(job: &str, at: OffsetDateTime) -> String {
    let utc = at.to_offset(UtcOffset::UTC);
    let whole = utc.replace_nanosecond(0).unwrap_or(utc);
    let text = whole
        .format(&Rfc3339)
        .unwrap_or_else(|_| whole.unix_timestamp().to_string());
    format!("{job}:{text}")
}
