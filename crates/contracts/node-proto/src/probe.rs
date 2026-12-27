//! Host probes and their debounce (spec 025 decision 17a).
//!
//! The agent probes its host every [`EVERY_MS`] and sends the readings as one `probes` event
//! ([`Readings`]). One never opens a session to a host to check it: it keeps each probe's
//! [`Standing`] and counts a finding only after [`READINGS`] readings that are not passing over
//! at least [`OVER_MS`] ([`debounce`]). Then it flips the node target's health and signals the
//! node's reconcile program (`checkup`), which decides what to do. A passing reading clears it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::doctor::Status;

/// How often the agent probes, in milliseconds.
pub const EVERY_MS: u64 = 10_000;
/// Readings a finding needs before it counts.
pub const READINGS: u32 = 5;
/// The least time those readings span, in milliseconds.
pub const OVER_MS: u64 = 30_000;
/// A standing whose last reading is older than this starts again (the link was down meanwhile).
pub const STALE_MS: u64 = 6 * EVERY_MS;

/// Free space where the engine keeps its data.
pub const DISK: &str = "disk";
/// Free inodes there.
pub const INODES: &str = "inodes";
/// The host clock against One's.
pub const CLOCK: &str = "clock";
/// One's host name resolves (IPv4 and IPv6).
pub const DNS: &str = "dns";
/// The container engine answers.
pub const ENGINE: &str = "engine";

/// The event kind that carries [`Readings`].
pub const EVENT: &str = "probes";

/// One probe's reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    /// The probe ([`DISK`], [`INODES`], [`CLOCK`], [`DNS`], [`ENGINE`], or a newer one).
    pub probe: String,
    /// What it found.
    pub status: Status,
    /// What it measured, for a person (`{ "free_mib": 812 }`).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
}

impl Reading {
    /// A reading.
    #[must_use]
    pub fn new(probe: &str, status: Status, detail: Value) -> Self {
        Self {
            probe: probe.to_owned(),
            status,
            detail,
        }
    }
}

/// The data of a `probes` event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Readings {
    /// Every probe's reading, taken together.
    pub readings: Vec<Reading>,
}

/// Where a probe stands on One: the run of readings that were not passing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Standing {
    /// The latest reading's status (`warn` or `fail`).
    pub status: Status,
    /// Readings in the run.
    pub readings: u32,
    /// When the run began.
    pub first_at_ms: u64,
    /// The run's latest reading.
    pub last_at_ms: u64,
    /// Whether it counts as a finding (health flipped, `checkup` sent).
    pub counted: bool,
}

/// What a reading changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Nothing a person or the reconcile program must hear about.
    None,
    /// The finding counts from now: the node is degraded, `checkup` is sent.
    Counted,
    /// A counted finding cleared: the node is healthy again, `checkup` is sent.
    Cleared,
}

/// The next standing of a probe after a reading at `at_ms`, and what changed. `None`: the probe
/// passes and nothing is kept.
#[must_use]
pub fn debounce(
    previous: Option<&Standing>,
    status: Status,
    at_ms: u64,
) -> (Option<Standing>, Change) {
    if !matches!(status, Status::Warn | Status::Fail) {
        let change = if previous.is_some_and(|p| p.counted) {
            Change::Cleared
        } else {
            Change::None
        };
        return (None, change);
    }
    let fresh = Standing {
        status,
        readings: 1,
        first_at_ms: at_ms,
        last_at_ms: at_ms,
        counted: false,
    };
    let mut next = match previous {
        Some(p) if at_ms.saturating_sub(p.last_at_ms) <= STALE_MS => Standing {
            status,
            readings: p.readings.saturating_add(1),
            last_at_ms: at_ms.max(p.last_at_ms),
            ..*p
        },
        // A stale run (the link was down) starts again; a counted one stays counted.
        Some(p) => Standing {
            counted: p.counted,
            ..fresh
        },
        None => fresh,
    };
    let counts =
        next.readings >= READINGS && next.last_at_ms.saturating_sub(next.first_at_ms) >= OVER_MS;
    let change = if counts && !next.counted {
        Change::Counted
    } else {
        Change::None
    };
    next.counted |= counts;
    (Some(next), change)
}

#[cfg(test)]
mod tests {
    use super::{Change, EVERY_MS, Reading, Readings, Standing, debounce};
    use crate::doctor::Status;

    /// Feeds readings `EVERY_MS` apart; answers the changes.
    fn feed(statuses: &[Status]) -> (Option<Standing>, Vec<Change>) {
        let mut standing = None;
        let mut changes = Vec::new();
        for (i, status) in statuses.iter().enumerate() {
            let at = 1_000_000 + u64::try_from(i).unwrap() * EVERY_MS;
            let (next, change) = debounce(standing.as_ref(), *status, at);
            standing = next;
            changes.push(change);
        }
        (standing, changes)
    }

    #[test]
    fn a_finding_counts_after_five_readings_over_thirty_seconds_once() {
        use Status::{Fail, Pass, Warn};
        // A-H04-18: the fifth reading (40 s after the first) counts, once.
        let (standing, changes) = feed(&[Fail, Fail, Warn, Fail, Fail, Fail, Fail]);
        assert_eq!(
            changes,
            [
                Change::None,
                Change::None,
                Change::None,
                Change::None,
                Change::Counted,
                Change::None,
                Change::None
            ]
        );
        assert!(standing.unwrap().counted);
        // A passing reading clears it, once.
        let (_, changes) = feed(&[Fail, Fail, Fail, Fail, Fail, Pass, Pass]);
        assert_eq!(
            changes[4..],
            [Change::Counted, Change::Cleared, Change::None]
        );
    }

    #[test]
    fn a_flapping_probe_never_counts() {
        use Status::{Fail, Pass};
        let flapping: Vec<Status> = (0..40)
            .map(|i| if i % 3 == 2 { Pass } else { Fail })
            .collect();
        let (_, changes) = feed(&flapping);
        assert!(changes.iter().all(|c| *c == Change::None), "{changes:?}");
        // Known-good control: the same probe failing steadily counts.
        let (_, changes) = feed(&[Fail; 6]);
        assert!(changes.contains(&Change::Counted));
    }

    #[test]
    fn five_quick_readings_are_not_enough_and_a_stale_run_starts_again() {
        let mut standing = None;
        for i in 0..10 {
            let (next, change) = debounce(standing.as_ref(), Status::Fail, 1_000 + i * 1_000);
            assert_eq!(change, Change::None, "ten readings over 9 s");
            standing = next;
        }
        assert_eq!(standing.unwrap().readings, 10);
        // After a gap longer than six probe intervals the run begins anew.
        let (next, _) = debounce(standing.as_ref(), Status::Fail, 1_000_000);
        assert_eq!(next.unwrap().readings, 1);
    }

    #[test]
    fn readings_travel_as_json() {
        let readings = Readings {
            readings: vec![Reading::new(
                super::DISK,
                Status::Warn,
                serde_json::json!({ "free_mib": 812 }),
            )],
        };
        let value = serde_json::to_value(&readings).unwrap();
        assert_eq!(value["readings"][0]["status"], "warn");
        assert_eq!(serde_json::from_value::<Readings>(value).unwrap(), readings);
    }
}
