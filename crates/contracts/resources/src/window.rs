//! Maintenance windows (spec 022 / H01 decision 28): when disruptive work on a subject may run.
//!
//! `{"days":["sun"],"start_utc":"02:00","minutes":120}` opens every listed day at `start_utc` for
//! `minutes` (1–1440, so a window may cross midnight into the next day). An absent window
//! (`Option::None` where a subject stores one) means "any time". Waiting for a window is spec
//! H02's program gate; nodes, clusters, databases, hosts and VM hosts (H26, H28–H31) store one
//! window per subject in their own tables.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime, Time};

/// A day of the week, as stored (`mon` … `sun`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    /// Monday.
    Mon,
    /// Tuesday.
    Tue,
    /// Wednesday.
    Wed,
    /// Thursday.
    Thu,
    /// Friday.
    Fri,
    /// Saturday.
    Sat,
    /// Sunday.
    Sun,
}

impl Weekday {
    fn of(day: time::Weekday) -> Self {
        match day {
            time::Weekday::Monday => Self::Mon,
            time::Weekday::Tuesday => Self::Tue,
            time::Weekday::Wednesday => Self::Wed,
            time::Weekday::Thursday => Self::Thu,
            time::Weekday::Friday => Self::Fri,
            time::Weekday::Saturday => Self::Sat,
            time::Weekday::Sunday => Self::Sun,
        }
    }
}

/// A half-open time interval `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval {
    /// The first instant inside.
    pub start: OffsetDateTime,
    /// The first instant after.
    pub end: OffsetDateTime,
}

impl Interval {
    /// Whether `at` is inside.
    #[must_use]
    pub fn contains(&self, at: OffsetDateTime) -> bool {
        self.start <= at && at < self.end
    }
}

/// The stored form, checked by [`MaintenanceWindow::new`] when read.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    days: Vec<Weekday>,
    start_utc: String,
    minutes: u32,
}

/// A weekly maintenance window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Stored", into = "Stored")]
pub struct MaintenanceWindow {
    days: Vec<Weekday>,
    start: Time,
    minutes: u32,
}

impl TryFrom<Stored> for MaintenanceWindow {
    type Error = String;

    fn try_from(s: Stored) -> Result<Self, String> {
        Self::new(s.days, &s.start_utc, s.minutes)
    }
}

impl From<MaintenanceWindow> for Stored {
    fn from(w: MaintenanceWindow) -> Self {
        Self {
            start_utc: w.start_utc(),
            days: w.days,
            minutes: w.minutes,
        }
    }
}

/// The longest window: a whole day.
pub const MAX_MINUTES: u32 = 24 * 60;

impl MaintenanceWindow {
    /// A window opening on `days` at `start_utc` (`HH:MM`, 24-hour, UTC) for `minutes`.
    ///
    /// # Errors
    /// No day, a time that is not `HH:MM`, or `minutes` outside 1–1440.
    pub fn new(mut days: Vec<Weekday>, start_utc: &str, minutes: u32) -> Result<Self, String> {
        days.sort_unstable();
        days.dedup();
        if days.is_empty() {
            return Err("a maintenance window names at least one day".into());
        }
        if !(1..=MAX_MINUTES).contains(&minutes) {
            return Err(format!(
                "a maintenance window lasts 1 to {MAX_MINUTES} minutes"
            ));
        }
        let start = parse_hhmm(start_utc)
            .ok_or_else(|| format!("`{start_utc}` is not a time (HH:MM, UTC)"))?;
        Ok(Self {
            days,
            start,
            minutes,
        })
    }

    /// The days it opens on, sorted.
    #[must_use]
    pub fn days(&self) -> &[Weekday] {
        &self.days
    }

    /// The opening time, `HH:MM` UTC.
    #[must_use]
    pub fn start_utc(&self) -> String {
        format!("{:02}:{:02}", self.start.hour(), self.start.minute())
    }

    /// How long it stays open.
    #[must_use]
    pub const fn minutes(&self) -> u32 {
        self.minutes
    }

    /// The occurrence that opens on the date of `day` (UTC), if `day` is a listed weekday.
    fn occurrence_on(&self, day: OffsetDateTime) -> Option<Interval> {
        let day = day.to_offset(time::UtcOffset::UTC);
        if !self.days.contains(&Weekday::of(day.weekday())) {
            return None;
        }
        let start = day.replace_time(self.start);
        Some(Interval {
            start,
            end: start + Duration::minutes(i64::from(self.minutes)),
        })
    }

    /// Whether the window is open at `at`.
    #[must_use]
    pub fn contains(&self, at: OffsetDateTime) -> bool {
        // An occurrence is at most a day long, so one that started yesterday may still be open.
        [Duration::days(-1), Duration::ZERO]
            .into_iter()
            .filter_map(|shift| self.occurrence_on(at + shift))
            .any(|occurrence| occurrence.contains(at))
    }

    /// The first occurrence that is open at or after `after`: the current one when the window is
    /// open at `after` (its `start` is then not after `after`), otherwise the next one.
    #[must_use]
    pub fn next_open(&self, after: OffsetDateTime) -> Interval {
        // Yesterday's occurrence may still be open; every listed day recurs within 7 days.
        for shift in -1..=7 {
            if let Some(occurrence) = self.occurrence_on(after + Duration::days(shift))
                && occurrence.end > after
            {
                return occurrence;
            }
        }
        // Unreachable for a window with a day (checked when it was made): one occurrence a
        // week always ends after `after`. Answer "open now" rather than never.
        Interval {
            start: after,
            end: after + Duration::minutes(i64::from(self.minutes)),
        }
    }
}

fn parse_hhmm(text: &str) -> Option<Time> {
    let (h, m) = text.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let (h, m): (u8, u8) = (h.parse().ok()?, m.parse().ok()?);
    Time::from_hms(h, m, 0).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;
    use time::{Duration, OffsetDateTime};

    use super::{MaintenanceWindow, Weekday};

    const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];

    /// The brute-force reference: every minute of `[from, from + days)` marked open or not, by
    /// walking each day and marking each minute of each occurrence one by one.
    fn minute_map(w: &MaintenanceWindow, from: OffsetDateTime, days: i64) -> Vec<bool> {
        let total = usize::try_from(days * 24 * 60).unwrap();
        let mut open = vec![false; total];
        let start_minute = i64::from(w.start.hour()) * 60 + i64::from(w.start.minute());
        // Occurrences that start the day before `from` can reach into the map.
        for day in -1..days {
            let date = from + Duration::days(day);
            if !w.days.contains(&Weekday::of(date.weekday())) {
                continue;
            }
            for m in 0..i64::from(w.minutes) {
                let index = day * 24 * 60 + start_minute + m;
                if let Ok(i) = usize::try_from(index)
                    && i < total
                {
                    open[i] = true;
                }
            }
        }
        open
    }

    /// A small deterministic generator (no extra dependency).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, below: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % below
        }
    }

    /// A-H01-15: `contains` and `next_open` agree with a minute-by-minute scan for random
    /// windows (week wrap and midnight-crossing ones included) and random instants.
    #[test]
    fn agrees_with_a_brute_force_minute_scan() {
        let mut rng = Lcg(7);
        let base = datetime!(2026-11-01 00:00 UTC); // a Sunday
        for case in 0..200 {
            let mut days: Vec<Weekday> = ALL.iter().copied().filter(|_| rng.next(3) == 0).collect();
            if days.is_empty() {
                days.push(ALL[usize::try_from(rng.next(7)).unwrap()]);
            }
            let start = format!("{:02}:{:02}", rng.next(24), rng.next(60));
            let minutes = u32::try_from(1 + rng.next(1440)).unwrap();
            let w = MaintenanceWindow::new(days, &start, minutes).unwrap();
            let map = minute_map(&w, base, 24);
            for _ in 0..40 {
                let offset = i64::try_from(rng.next(14 * 24 * 60)).unwrap();
                let at = base + Duration::minutes(offset);
                let index = usize::try_from(offset).unwrap();
                assert_eq!(w.contains(at), map[index], "case {case} {w:?} at {at}");
                let open = w.next_open(at);
                let first = (index..map.len()).find(|i| map[*i]).unwrap();
                let first = base + Duration::minutes(i64::try_from(first).unwrap());
                assert_eq!(
                    open.start.max(at),
                    first,
                    "case {case} {w:?} at {at}: {open:?}"
                );
                assert!(open.contains(first));
                assert_eq!(
                    open.end - open.start,
                    Duration::minutes(i64::from(w.minutes))
                );
            }
        }
    }

    #[test]
    fn midnight_and_week_wrap() {
        // Sunday 23:00 for two hours reaches Monday 01:00.
        let w = MaintenanceWindow::new(vec![Weekday::Sun], "23:00", 120).unwrap();
        assert!(w.contains(datetime!(2026-11-08 23:30 UTC))); // Sunday
        assert!(w.contains(datetime!(2026-11-09 00:59 UTC))); // Monday
        assert!(!w.contains(datetime!(2026-11-09 01:00 UTC)));
        assert!(!w.contains(datetime!(2026-11-08 22:59 UTC)));
        // From a Monday afternoon the next one is six days later.
        let next = w.next_open(datetime!(2026-11-09 12:00 UTC));
        assert_eq!(next.start, datetime!(2026-11-15 23:00 UTC));
        // Inside the window: the current occurrence.
        let now = w.next_open(datetime!(2026-11-09 00:30 UTC));
        assert_eq!(now.start, datetime!(2026-11-08 23:00 UTC));
    }

    #[test]
    fn the_stored_form_round_trips_and_is_checked() {
        let w: MaintenanceWindow = serde_json::from_value(
            json!({ "days": ["sun"], "start_utc": "02:00", "minutes": 120 }),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&w).unwrap(),
            json!({ "days": ["sun"], "start_utc": "02:00", "minutes": 120 })
        );
        for bad in [
            json!({ "days": [], "start_utc": "02:00", "minutes": 1 }),
            json!({ "days": ["sun"], "start_utc": "2:00", "minutes": 1 }),
            json!({ "days": ["sun"], "start_utc": "24:00", "minutes": 1 }),
            json!({ "days": ["sun"], "start_utc": "02:00", "minutes": 0 }),
            json!({ "days": ["sun"], "start_utc": "02:00", "minutes": 1441 }),
            json!({ "days": ["sunday"], "start_utc": "02:00", "minutes": 1 }),
        ] {
            assert!(
                serde_json::from_value::<MaintenanceWindow>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }
}
