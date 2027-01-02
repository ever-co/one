//! When a schedule fires (spec 082): real zones on their real change dates in 2026, both directions
//! and both hemispheres, a zone whose clock changes by 30 minutes, a zone that changes at midnight,
//! and one that stopped changing; a fixed time at 02:30 and at 01:30, and an interval of 15
//! minutes; the refusals; and `vectors.jsonl`, 200 cases found by the independent brute force of
//! `tools/schedule-vectors.mjs`.
//!
//! Every expected time below is an instant in UTC; the comment beside it is the wall clock.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test: a failed assertion is the failure"
)]

use ever_one_schedule_api::{Cron, Zone, key};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

fn at(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).unwrap()
}

fn text(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap()
}

/// The first `n` fires of `cron` in `zone` after `after`, each found from the one before.
fn fires(cron: &str, zone: &str, after: &str, n: usize) -> Vec<String> {
    let cron = Cron::parse(cron).unwrap();
    let zone = Zone::parse(zone).unwrap();
    let mut out = Vec::new();
    let mut from = at(after);
    for _ in 0..n {
        let Some(next) = cron.next_after(from, zone) else {
            break;
        };
        out.push(text(next));
        from = next;
    }
    out
}

// ---- a fixed time: exactly once a day ---------------------------------------------------------

#[test]
fn a_fixed_time_the_clock_skips_fires_once_at_the_end_of_the_skip() {
    // New York, 2026-03-08: 02:00 EST becomes 03:00 EDT; 02:30 does not exist.
    assert_eq!(
        fires("30 2 * * *", "America/New_York", "2026-03-07T12:00:00Z", 3),
        [
            "2026-03-08T07:00:00Z", // 03:00 EDT, the first instant after the skip
            "2026-03-09T06:30:00Z", // 02:30 EDT
            "2026-03-10T06:30:00Z",
        ]
    );
    // Berlin, 2026-03-29: 02:00 CET becomes 03:00 CEST.
    assert_eq!(
        fires("30 2 * * *", "Europe/Berlin", "2026-03-28T12:00:00Z", 2),
        ["2026-03-29T01:00:00Z", "2026-03-30T00:30:00Z"]
    );
    // Sydney (south), 2026-10-04: 02:00 AEST becomes 03:00 AEDT.
    assert_eq!(
        fires("30 2 * * *", "Australia/Sydney", "2026-10-03T00:00:00Z", 2),
        ["2026-10-03T16:00:00Z", "2026-10-04T15:30:00Z"]
    );
    // Lord Howe Island, 2026-10-04: the clock moves 30 minutes, 02:00 becomes 02:30.
    assert_eq!(
        fires(
            "15 2 * * *",
            "Australia/Lord_Howe",
            "2026-10-03T00:00:00Z",
            2
        ),
        [
            "2026-10-03T15:30:00Z", // 02:30 +11
            "2026-10-04T15:15:00Z", // 02:15 +11
        ]
    );
}

#[test]
fn a_fixed_time_the_clock_repeats_fires_on_its_first_pass_only() {
    // New York, 2026-11-01: 02:00 EDT becomes 01:00 EST; 01:30 happens twice.
    assert_eq!(
        fires("30 1 * * *", "America/New_York", "2026-10-31T12:00:00Z", 3),
        [
            "2026-11-01T05:30:00Z", // 01:30 EDT; not 01:30 EST, an hour later
            "2026-11-02T06:30:00Z", // 01:30 EST
            "2026-11-03T06:30:00Z",
        ]
    );
    // Asked between the two passes: the second is not a fire.
    assert_eq!(
        fires("30 1 * * *", "America/New_York", "2026-11-01T05:30:00Z", 1),
        ["2026-11-02T06:30:00Z"]
    );
    // Berlin, 2026-10-25: 03:00 CEST becomes 02:00 CET; 02:30 happens twice.
    assert_eq!(
        fires("30 2 * * *", "Europe/Berlin", "2026-10-24T12:00:00Z", 2),
        ["2026-10-25T00:30:00Z", "2026-10-26T01:30:00Z"]
    );
    // Sydney (south), 2026-04-05: 03:00 AEDT becomes 02:00 AEST.
    assert_eq!(
        fires("30 2 * * *", "Australia/Sydney", "2026-04-04T00:00:00Z", 2),
        ["2026-04-04T15:30:00Z", "2026-04-05T16:30:00Z"]
    );
    // Lord Howe Island, 2026-04-05: 02:00 +11 becomes 01:30 +10:30; 01:45 happens twice.
    assert_eq!(
        fires(
            "45 1 * * *",
            "Australia/Lord_Howe",
            "2026-04-04T00:00:00Z",
            2
        ),
        ["2026-04-04T14:45:00Z", "2026-04-05T15:15:00Z"]
    );
}

#[test]
fn a_fixed_time_the_change_does_not_touch_fires_as_on_any_day() {
    // 01:30 on the day New York skips 02:00-03:00, and 02:30 on the day it repeats 01:00-02:00.
    assert_eq!(
        fires("30 1 * * *", "America/New_York", "2026-03-07T12:00:00Z", 2),
        ["2026-03-08T06:30:00Z", "2026-03-09T05:30:00Z"]
    );
    assert_eq!(
        fires("30 2 * * *", "America/New_York", "2026-10-31T12:00:00Z", 2),
        ["2026-11-01T07:30:00Z", "2026-11-02T07:30:00Z"]
    );
}

#[test]
fn a_zone_that_changes_at_midnight() {
    // Santiago, 2026-09-06: 00:00 -04 becomes 01:00 -03, so midnight does not exist.
    assert_eq!(
        fires("0 0 * * *", "America/Santiago", "2026-09-05T00:00:00Z", 3),
        [
            "2026-09-05T04:00:00Z",
            "2026-09-06T04:00:00Z", // 01:00 -03, the end of the skip
            "2026-09-07T03:00:00Z",
        ]
    );
    // Santiago, 2026-04-05: 00:00 -03 becomes 23:00 -04 on the 4th; 23:30 happens twice.
    assert_eq!(
        fires("30 23 * * *", "America/Santiago", "2026-04-04T12:00:00Z", 2),
        ["2026-04-05T02:30:00Z", "2026-04-06T03:30:00Z"]
    );
}

#[test]
fn a_zone_that_stopped_changing_its_clock() {
    // Sao Paulo skipped midnight on 2018-11-04 and has not changed its clock since 2019.
    assert_eq!(
        fires("0 0 * * *", "America/Sao_Paulo", "2018-11-03T00:00:00Z", 3),
        [
            "2018-11-03T03:00:00Z",
            "2018-11-04T03:00:00Z", // 01:00 -02, the end of the skip
            "2018-11-05T02:00:00Z",
        ]
    );
    assert_eq!(
        fires("0 0 * * *", "America/Sao_Paulo", "2026-10-31T00:00:00Z", 3),
        [
            "2026-10-31T03:00:00Z",
            "2026-11-01T03:00:00Z",
            "2026-11-02T03:00:00Z",
        ]
    );
}

#[test]
fn utc_has_no_change() {
    assert_eq!(Zone::parse("UTC").unwrap(), Zone::UTC);
    assert_eq!(Zone::UTC.name(), "UTC");
    assert_eq!(
        fires("30 2 * * *", "UTC", "2026-11-09T00:00:00Z", 2),
        ["2026-11-09T02:30:00Z", "2026-11-10T02:30:00Z"]
    );
}

#[test]
fn skipped_times_moved_onto_one_instant_fire_once() {
    assert_eq!(
        fires(
            "15,45 2 * * *",
            "America/New_York",
            "2026-03-08T06:00:00Z",
            3
        ),
        [
            "2026-03-08T07:00:00Z",
            "2026-03-09T06:15:00Z",
            "2026-03-09T06:45:00Z",
        ]
    );
    assert_eq!(
        fires("0 2,3 * * *", "America/New_York", "2026-03-08T06:00:00Z", 3),
        [
            "2026-03-08T07:00:00Z",
            "2026-03-09T06:00:00Z",
            "2026-03-09T07:00:00Z",
        ]
    );
}

// ---- an interval: real elapsed time -----------------------------------------------------------

#[test]
fn every_fifteen_minutes_stays_fifteen_minutes_apart_across_both_changes() {
    // New York forward: 01:45 EST, then 03:00 EDT.
    assert_eq!(
        fires(
            "*/15 * * * *",
            "America/New_York",
            "2026-03-08T06:30:00Z",
            4
        ),
        [
            "2026-03-08T06:45:00Z",
            "2026-03-08T07:00:00Z",
            "2026-03-08T07:15:00Z",
            "2026-03-08T07:30:00Z",
        ]
    );
    // New York back: 01:45 EDT, then 01:00 EST, and on.
    assert_eq!(
        fires(
            "*/15 * * * *",
            "America/New_York",
            "2026-11-01T05:30:00Z",
            5
        ),
        [
            "2026-11-01T05:45:00Z",
            "2026-11-01T06:00:00Z",
            "2026-11-01T06:15:00Z",
            "2026-11-01T06:30:00Z",
            "2026-11-01T06:45:00Z",
        ]
    );
    // Berlin back.
    assert_eq!(
        fires("*/15 * * * *", "Europe/Berlin", "2026-10-25T00:30:00Z", 3),
        [
            "2026-10-25T00:45:00Z",
            "2026-10-25T01:00:00Z",
            "2026-10-25T01:15:00Z",
        ]
    );
    // Lord Howe back by 30 minutes, then forward by 30 minutes.
    assert_eq!(
        fires(
            "*/15 * * * *",
            "Australia/Lord_Howe",
            "2026-04-04T14:30:00Z",
            4
        ),
        [
            "2026-04-04T14:45:00Z",
            "2026-04-04T15:00:00Z",
            "2026-04-04T15:15:00Z",
            "2026-04-04T15:30:00Z",
        ]
    );
    assert_eq!(
        fires(
            "*/15 * * * *",
            "Australia/Lord_Howe",
            "2026-10-03T15:00:00Z",
            2
        ),
        ["2026-10-03T15:15:00Z", "2026-10-03T15:30:00Z"]
    );
}

#[test]
fn every_hour_stays_an_hour_apart_across_both_changes() {
    assert_eq!(
        fires("0 * * * *", "America/New_York", "2026-11-01T04:00:00Z", 3),
        [
            "2026-11-01T05:00:00Z", // 01:00 EDT
            "2026-11-01T06:00:00Z", // 01:00 EST
            "2026-11-01T07:00:00Z", // 02:00 EST
        ]
    );
    assert_eq!(
        fires("0 * * * *", "America/New_York", "2026-03-08T06:00:00Z", 2),
        ["2026-03-08T07:00:00Z", "2026-03-08T08:00:00Z"]
    );
}

#[test]
fn a_step_of_hours_keeps_its_wall_clock_hours() {
    // Every two hours: the one span across a change is three hours, as the documentation says.
    assert_eq!(
        fires("0 */2 * * *", "America/New_York", "2026-03-08T04:00:00Z", 3),
        [
            "2026-03-08T05:00:00Z", // 00:00 EST
            "2026-03-08T08:00:00Z", // 04:00 EDT
            "2026-03-08T10:00:00Z",
        ]
    );
    assert_eq!(
        fires("0 */2 * * *", "America/New_York", "2026-11-01T03:00:00Z", 3),
        [
            "2026-11-01T04:00:00Z", // 00:00 EDT
            "2026-11-01T07:00:00Z", // 02:00 EST
            "2026-11-01T09:00:00Z",
        ]
    );
}

// ---- the grammar ------------------------------------------------------------------------------

#[test]
fn fixed_and_interval() {
    for fixed in [
        "30 2 * * *",
        "0 9,17 * * 1-5",
        "@daily",
        "@weekly",
        "0 0 1 JAN *",
    ] {
        assert!(Cron::parse(fixed).unwrap().is_fixed(), "{fixed}");
    }
    for interval in [
        "*/15 * * * *",
        "0 * * * *",
        "0 9-17 * * *",
        "@hourly",
        "0 */2 * * *",
        "0 1-2 * * *",
    ] {
        assert!(!Cron::parse(interval).unwrap().is_fixed(), "{interval}");
    }
}

/// A list of hours is fixed and a range an interval: on the day New York repeats 01:00-02:00 (1
/// November 2026, 06:00 UTC), `0 1,2 * * *` fires 01:00 on its first pass only, and `0 1-2 * * *`
/// on both.
#[test]
fn a_list_of_hours_is_fixed_and_a_range_is_an_interval_on_a_repeated_hour() {
    assert_eq!(
        fires("0 1,2 * * *", "America/New_York", "2026-11-01T04:00:00Z", 3),
        [
            "2026-11-01T05:00:00Z", // 01:00 EDT
            "2026-11-01T07:00:00Z", // 02:00 EST
            "2026-11-02T06:00:00Z", // 01:00 EST the next day
        ]
    );
    assert_eq!(
        fires("0 1-2 * * *", "America/New_York", "2026-11-01T04:00:00Z", 3),
        [
            "2026-11-01T05:00:00Z", // 01:00 EDT
            "2026-11-01T06:00:00Z", // 01:00 EST
            "2026-11-01T07:00:00Z", // 02:00 EST
        ]
    );
}

#[test]
fn names_and_nicknames() {
    let same = |a: &str, b: &str| {
        assert_eq!(
            fires(a, "UTC", "2026-11-09T00:00:00Z", 5),
            fires(b, "UTC", "2026-11-09T00:00:00Z", 5),
            "{a} and {b}"
        );
    };
    same("0 9 * * mon-FRI", "0 9 * * 1-5");
    same("0 0 1 jan,Jul *", "0 0 1 1,7 *");
    same("0 0 * * sun", "0 0 * * 0");
    same("@yearly", "0 0 1 1 *");
    same("@monthly", "0 0 1 * *");
    same("@weekly", "0 0 * * SUN");
    same("@daily", "0 0 * * *");
    same("@hourly", "0 * * * *");
    assert_eq!(Cron::parse("@daily").unwrap().as_str(), "@daily");
    assert_eq!(Cron::parse("  0 0 * * *  ").unwrap().as_str(), "0 0 * * *");
}

#[test]
fn both_day_fields_restricted_means_either() {
    // November 2026: Fridays are the 6th, the 13th and the 20th.
    assert_eq!(
        fires("0 0 13 * FRI", "UTC", "2026-11-01T00:00:00Z", 3),
        [
            "2026-11-06T00:00:00Z",
            "2026-11-13T00:00:00Z",
            "2026-11-20T00:00:00Z",
        ]
    );
    // `*/2` restricts a day field as a range does: odd days or Fridays.
    assert_eq!(
        fires("0 0 */2 * FRI", "UTC", "2026-11-01T00:00:00Z", 4),
        [
            "2026-11-03T00:00:00Z",
            "2026-11-05T00:00:00Z",
            "2026-11-06T00:00:00Z",
            "2026-11-07T00:00:00Z",
        ]
    );
    // A day field with an item `*` (or `*/1`), anywhere in its list, restricts with the other:
    // every Friday; the 13th of each month.
    assert_eq!(
        fires("0 0 */1 * FRI", "UTC", "2026-11-01T00:00:00Z", 3),
        [
            "2026-11-06T00:00:00Z",
            "2026-11-13T00:00:00Z",
            "2026-11-20T00:00:00Z",
        ]
    );
    assert_eq!(
        fires("0 0 13 * 5,*", "UTC", "2026-11-01T00:00:00Z", 3),
        [
            "2026-11-13T00:00:00Z",
            "2026-12-13T00:00:00Z",
            "2027-01-13T00:00:00Z",
        ]
    );
}

/// A step larger than its field's range names the range's first value only: `1-59/4294967295` is
/// minute 1, after 00:59 the next is 01:01. A step up to the largest signed 64-bit number is read;
/// a larger one is refused.
#[test]
fn a_step_larger_than_the_field_names_its_first_value() {
    for cron in [
        "1-59/4294967295 * * * *",
        "1-59/9223372036854775807 * * * *",
    ] {
        assert_eq!(
            fires(cron, "UTC", "2026-11-09T00:59:00Z", 2),
            ["2026-11-09T01:01:00Z", "2026-11-09T02:01:00Z"],
            "{cron}"
        );
    }
    let error = Cron::parse("1-59/9223372036854775808 * * * *").unwrap_err();
    assert_eq!(
        (error.field, error.part.as_str()),
        ("minute", "1-59/9223372036854775808")
    );
    assert!(error.reason.contains("too large"), "{error}");
}

/// The time a schedule not looked at for a while runs for: the latest at or before now.
#[test]
fn the_latest_fire_at_or_before_an_instant() {
    let last = |cron: &str, zone: &str, at_: &str| {
        Cron::parse(cron)
            .unwrap()
            .last_at_or_before(at(at_), Zone::parse(zone).unwrap())
            .map(text)
    };
    let some = |t: &str| Some(t.to_owned());
    assert_eq!(
        last("*/15 * * * *", "UTC", "2026-11-09T02:37:10Z"),
        some("2026-11-09T02:30:00Z")
    );
    assert_eq!(
        last("*/15 * * * *", "UTC", "2026-11-09T02:30:00Z"),
        some("2026-11-09T02:30:00Z")
    );
    // On the second pass of a repeated hour, a fixed time's latest is its first pass.
    assert_eq!(
        last("30 1 * * *", "America/New_York", "2026-11-01T06:45:00Z"),
        some("2026-11-01T05:30:00Z")
    );
    // A skipped time's latest is the end of the skip, from that instant on.
    assert_eq!(
        last("30 2 * * *", "America/New_York", "2026-03-08T07:00:00Z"),
        some("2026-03-08T07:00:00Z")
    );
    assert_eq!(
        last("30 2 * * *", "America/New_York", "2026-03-08T06:59:59Z"),
        some("2026-03-07T07:30:00Z")
    );
    assert_eq!(
        last("0 0 29 2 *", "UTC", "2026-11-09T00:00:00Z"),
        some("2024-02-29T00:00:00Z")
    );
    // 29 February 2096, then none until 2104: past five years.
    assert_eq!(last("0 0 29 2 *", "UTC", "2104-01-01T00:00:00Z"), None);
}

#[test]
fn a_rare_schedule_and_the_five_year_horizon() {
    assert_eq!(
        fires("0 0 29 2 *", "UTC", "2026-11-09T00:00:00Z", 1),
        ["2028-02-29T00:00:00Z"]
    );
    // 2100 is not a leap year: after 2096 the next 29 February is in 2104, past five years.
    let cron = Cron::parse("0 0 29 2 *").unwrap();
    assert_eq!(cron.next_after(at("2097-03-01T00:00:00Z"), Zone::UTC), None);
}

#[test]
fn occurrences_lists_a_span_up_to_a_limit() {
    let cron = Cron::parse("*/15 * * * *").unwrap();
    let from = at("2026-11-09T00:00:00Z");
    let all = cron.occurrences(from, at("2026-11-09T01:00:00Z"), Zone::UTC, 10);
    assert_eq!(
        all.into_iter().map(text).collect::<Vec<_>>(),
        [
            "2026-11-09T00:15:00Z",
            "2026-11-09T00:30:00Z",
            "2026-11-09T00:45:00Z",
            "2026-11-09T01:00:00Z",
        ]
    );
    assert_eq!(
        cron.occurrences(from, at("2026-11-10T00:00:00Z"), Zone::UTC, 2)
            .len(),
        2
    );
    assert_eq!(
        cron.occurrences(from, from, Zone::UTC, 10),
        Vec::<time::OffsetDateTime>::new()
    );
}

#[test]
fn the_occurrence_key_is_the_instant_in_utc_to_the_second() {
    let berlin = at("2026-10-25T02:30:00.250+01:00");
    assert_eq!(key("cron:0", berlin), "cron:0:2026-10-25T01:30:00Z");
}

/// Each refused expression, the field named and the part named.
#[test]
fn what_the_grammar_does_not_have_is_refused_naming_the_field_and_the_part() {
    let refused = [
        ("0 0 L * *", "day of month", "L", "`L`"),
        ("0 0 15W * *", "day of month", "15W", "`W`"),
        ("0 0 LW * *", "day of month", "LW", "`W`"),
        ("0 0 * * 5L", "day of week", "5L", "`L`"),
        ("0 0 * * 5#3", "day of week", "5#3", "`#`"),
        ("0 0 ? * MON", "day of month", "?", "`?`"),
        ("0 0 * * MON+1", "day of week", "MON+1", "`+`"),
        ("0 0 0 * * *", "schedule", "0 0 0 * * *", "seconds"),
        ("0 0 * * * 2027", "schedule", "0 0 * * * 2027", "years"),
        ("0 0 * * *  * *", "schedule", "0 0 * * *  * *", "seconds"),
        ("@reboot", "schedule", "@reboot", "nickname"),
        ("@every 5m", "schedule", "@every 5m", "nickname"),
        ("@DAILY", "schedule", "@DAILY", "lower case"),
        ("@Hourly", "schedule", "@Hourly", "lower case"),
        ("  @daily ", "schedule", "@daily", "spaces around it"),
        ("@daily ", "schedule", "@daily", "spaces around it"),
        ("\t@weekly", "schedule", "@weekly", "spaces around it"),
        ("* * * *", "schedule", "* * * *", "4 fields"),
        ("", "schedule", "", "empty"),
        ("60 * * * *", "minute", "60", "outside 0-59"),
        ("0 24 * * *", "hour", "24", "outside 0-23"),
        ("0 0 0 * *", "day of month", "0", "outside 1-31"),
        ("0 0 32 * *", "day of month", "32", "outside 1-31"),
        ("0 0 * 13 *", "month", "13", "outside 1-12"),
        ("0 0 * * 8", "day of week", "8", "outside 0-6"),
        ("0 0 * * 7", "day of week", "7", "outside 0-6"),
        ("0 0 * * 5-7", "day of week", "5-7", "outside 0-6"),
        ("0 0 * FOO *", "month", "FOO", "month name"),
        ("H * * * *", "minute", "H", "not a number"),
        ("5-1 * * * *", "minute", "5-1", "high to low"),
        ("*/0 * * * *", "minute", "*/0", "step of 0"),
        ("*/x * * * *", "minute", "*/x", "whole number"),
        ("5/15 * * * *", "minute", "5/15", "single value"),
        ("1,,2 * * * *", "minute", "1,,2", "empty item"),
        ("0 0 31 2 *", "day of month", "31", "never falls"),
        ("0 0 30,31 2 *", "day of month", "30,31", "never falls"),
    ];
    for (cron, field, part, says) in refused {
        let error = Cron::parse(cron).expect_err(cron);
        assert_eq!(error.field, field, "{cron}: {error}");
        assert_eq!(error.part, part.trim(), "{cron}: {error}");
        assert!(error.reason.contains(says), "{cron}: {error}");
        assert!(error.to_string().starts_with(field), "{cron}: {error}");
    }
    let long = format!("0 0 {} * *", vec!["1"; 70].join(","));
    assert_eq!(Cron::parse(&long).unwrap_err().field, "schedule");

    let zone = Zone::parse("Mars/Olympus_Mons").unwrap_err();
    assert_eq!(
        (zone.field, zone.part.as_str()),
        ("timezone", "Mars/Olympus_Mons")
    );
    // Accepted: 29 February falls in leap years; either day field may decide.
    for ok in ["0 0 29 2 *", "0 0 31 2 MON", "0 0 31 * *"] {
        Cron::parse(ok).unwrap();
    }
}

// ---- the vectors ------------------------------------------------------------------------------

/// 200 cases from `tools/schedule-vectors.mjs`, which visits every minute and reads the wall
/// clock from another implementation of the time-zone database: zones on their change dates in
/// 2026 and 2027 (Sao Paulo in 2018 and 2019, when it still changed), instants from six hours
/// before a change to two hours after, and steady zones on random days of 2026.
#[test]
fn the_vectors_agree_with_the_brute_force() {
    let file = include_str!("vectors.jsonl");
    let mut cases = 0;
    for line in file.lines().filter(|l| !l.trim().is_empty()) {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        let Some(cron) = case["cron"].as_str() else {
            continue;
        };
        let zone = case["zone"].as_str().unwrap();
        let after = case["after"].as_str().unwrap();
        let expected: Vec<String> = case["next"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            fires(cron, zone, after, expected.len()),
            expected,
            "{cron} in {zone} after {after}"
        );
        cases += 1;
    }
    assert_eq!(cases, 200);
}
