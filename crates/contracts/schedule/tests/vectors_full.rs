//! The full vector file (spec 040, acceptance A-H19-1): 2,000 expressions, each in twelve zones,
//! 24,000 cases found by the brute force of `tools/schedule-vectors.mjs --full`, which shares no
//! code with the crate. Seven zones change their clock now (both hemispheres, a 30-minute change,
//! one at midnight), Sao Paulo in the years it still did, four never do. Two cases in three of a
//! changing zone start near one of its changes.
//!
//! The controls show the file catches an evaluator with a wrong rule for the clock: one that reads
//! a zone at its standard offset all year fails thousands of cases, and one that drops a fixed time
//! the clock skips (rather than firing it at the end of the skip) fails the cases that file holds.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test: a failed assertion is the failure"
)]

use chrono::{TimeZone, Timelike};
use ever_one_schedule_api::{Cron, Zone};
use time::OffsetDateTime;

const FILE: &str = include_str!("vectors-full.jsonl");

struct Case {
    cron: String,
    zone: String,
    after: i64,
    next: Vec<i64>,
}

fn cases() -> Vec<Case> {
    let mut lines = FILE.lines().filter(|l| !l.trim().is_empty());
    let head: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(head["instants"], "unix seconds", "the file's header");
    let mut out = Vec::new();
    for line in lines {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        let cron = v["cron"].as_str().unwrap();
        for case in v["cases"].as_array().unwrap() {
            out.push(Case {
                cron: cron.to_owned(),
                zone: case[0].as_str().unwrap().to_owned(),
                after: case[1].as_i64().unwrap(),
                next: case[2]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t.as_i64().unwrap())
                    .collect(),
            });
        }
    }
    out
}

/// The first `n` fires of `cron` in `zone` after `after`, each found from the one before.
fn fires(cron: &Cron, zone: Zone, after: i64, n: usize) -> Vec<i64> {
    let mut out = Vec::new();
    let mut from = OffsetDateTime::from_unix_timestamp(after).unwrap();
    for _ in 0..n {
        let Some(next) = cron.next_after(from, zone) else {
            break;
        };
        out.push(next.unix_timestamp());
        from = next;
    }
    out
}

#[test]
fn the_full_vectors_agree_with_the_brute_force() {
    let cases = cases();
    assert_eq!(cases.len(), 24_000, "2,000 expressions in 12 zones");
    let mut zones = std::collections::BTreeSet::new();
    let mut wrong = Vec::new();
    for case in &cases {
        let cron =
            Cron::parse(&case.cron).unwrap_or_else(|e| panic!("`{}` is refused: {e}", case.cron));
        let zone = Zone::parse(&case.zone).unwrap();
        zones.insert(case.zone.clone());
        let got = fires(&cron, zone, case.after, 3);
        if got != case.next {
            wrong.push(format!(
                "{} in {} after {}: {:?}, the file says {:?}",
                case.cron, case.zone, case.after, got, case.next
            ));
        }
    }
    assert_eq!(zones.len(), 12);
    assert!(
        wrong.is_empty(),
        "{} of {} cases differ; the first: {:#?}",
        wrong.len(),
        cases.len(),
        &wrong[..wrong.len().min(5)]
    );
}

/// Each changing zone and a zone with its standard offset and no change of the clock.
const STANDARD: &[(&str, &str)] = &[
    ("America/New_York", "America/Panama"),
    ("America/Los_Angeles", "Etc/GMT+8"),
    ("America/Santiago", "America/La_Paz"),
    ("Europe/London", "Africa/Abidjan"),
    ("Europe/Berlin", "Africa/Lagos"),
    ("Australia/Sydney", "Australia/Brisbane"),
    ("Pacific/Auckland", "Etc/GMT-12"),
];

/// Control: an evaluator that ignores the change of the clock, reading each changing zone at its
/// standard offset all year, fails a large share of those zones' cases.
#[test]
fn an_evaluator_that_ignores_changes_of_the_clock_fails_the_file() {
    let (mut checked, mut failed) = (0, 0);
    for case in cases() {
        let Some((_, standard)) = STANDARD.iter().find(|(z, _)| *z == case.zone) else {
            continue;
        };
        let cron = Cron::parse(&case.cron).unwrap();
        checked += 1;
        if fires(&cron, Zone::parse(standard).unwrap(), case.after, 3) != case.next {
            failed += 1;
        }
    }
    assert_eq!(checked, 14_000);
    assert!(
        failed > checked / 4,
        "only {failed} of {checked} cases catch a zone read without its changes"
    );
}

/// The minutes and hours a fixed schedule names (its minute and hour fields are values or lists
/// of them), or `None` for an interval.
fn fixed_times(cron: &str) -> Option<(Vec<u32>, Vec<u32>)> {
    let text = match cron {
        "@yearly" => "0 0 1 1 *",
        "@monthly" => "0 0 1 * *",
        "@weekly" => "0 0 * * 0",
        "@daily" => "0 0 * * *",
        "@hourly" => "0 * * * *",
        other => other,
    };
    let mut fields = text.split_whitespace();
    let values =
        |field: &str| -> Option<Vec<u32>> { field.split(',').map(|v| v.parse().ok()).collect() };
    let minutes = values(fields.next()?)?;
    let hours = values(fields.next()?)?;
    Some((minutes, hours))
}

/// Control: the rule spec 040 decision 4 states for a time the clock skips (drop it) differs from
/// the crate's (fire it at the end of the skip, spec 082 Q-H61-8), and the file holds such cases:
/// a fire of a fixed schedule at a wall-clock time it does not name. An evaluator that dropped
/// them would fail each of these cases.
#[test]
fn an_evaluator_that_drops_a_skipped_fixed_time_fails_the_file() {
    let mut moved = 0;
    for case in cases() {
        let Some((minutes, hours)) = fixed_times(&case.cron) else {
            continue;
        };
        let tz: chrono_tz::Tz = case.zone.parse().unwrap();
        for t in &case.next {
            let wall = tz.timestamp_opt(*t, 0).unwrap();
            if !minutes.contains(&wall.minute()) || !hours.contains(&wall.hour()) {
                moved += 1;
            }
        }
    }
    assert!(
        moved >= 10,
        "only {moved} fires of a skipped fixed time: the file does not tell the two rules apart"
    );
}
