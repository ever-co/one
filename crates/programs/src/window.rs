//! Maintenance windows: when a disruptive program may run (decision 9a).
//!
//! The window itself is H01's type (`ever_one_resources_api::window`, spec 022 decision 28),
//! re-exported here; this module adds what the gate needs on top of it: the first opening a step
//! of a given budget fits in.

use time::{Duration, OffsetDateTime};

pub use ever_one_resources_api::window::{Interval, MaintenanceWindow, Weekday};

/// The first opening at or after `after` that stays open at least `need` from when it is entered
/// (the current opening counts from `after`). `None` when no opening is that long.
#[must_use]
pub fn next_fitting(
    window: &MaintenanceWindow,
    after: OffsetDateTime,
    need: Duration,
) -> Option<Interval> {
    if Duration::minutes(i64::from(window.minutes())) < need {
        return None;
    }
    let mut from = after;
    // Two openings a day at most overlap; a week's worth always holds one that fits.
    for _ in 0..16 {
        let open = window.next_open(from);
        let entered = if open.start < after {
            after
        } else {
            open.start
        };
        if open.end - entered >= need {
            return Some(Interval {
                start: entered,
                end: open.end,
            });
        }
        from = open.end;
    }
    None
}

#[cfg(test)]
mod tests {
    use time::Duration;
    use time::macros::datetime;

    use super::{MaintenanceWindow, Weekday, next_fitting};

    #[test]
    fn a_step_that_does_not_fit_waits_for_the_next_opening() {
        let w = MaintenanceWindow::new(vec![Weekday::Sun], "23:00", 60).expect("a window");
        // 23:50: ten minutes left, a 30-minute step goes to next week.
        let fit = next_fitting(&w, datetime!(2026-11-08 23:50 UTC), Duration::minutes(30))
            .expect("fits next week");
        assert_eq!(fit.start, datetime!(2026-11-15 23:00 UTC));
        // 23:10: fifty minutes left, it fits now.
        let now = next_fitting(&w, datetime!(2026-11-08 23:10 UTC), Duration::minutes(30))
            .expect("fits now");
        assert_eq!(now.start, datetime!(2026-11-08 23:10 UTC));
        // Never long enough.
        assert!(next_fitting(&w, datetime!(2026-11-08 20:00 UTC), Duration::minutes(90)).is_none());
    }

    #[test]
    fn the_stored_shape_is_h01s() {
        let w: MaintenanceWindow = serde_json::from_value(
            serde_json::json!({"days": ["mon", "sun"], "start_utc": "03:00", "minutes": 90}),
        )
        .expect("H01 decision 28's shape");
        assert_eq!(w.minutes(), 90);
        assert!(
            serde_json::from_value::<MaintenanceWindow>(
                serde_json::json!({"days": [], "start_utc": "03:00", "minutes": 90})
            )
            .is_err(),
            "an invalid window is refused when read"
        );
    }
}
