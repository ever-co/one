//! What collectors ship (spec 037 decision 12): one minute's aggregates of each series, never the
//! raw 10-second samples, which stay in the agent's ring.

use std::collections::BTreeMap;

use ever_one_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// One series' minute: what its 10-second samples came to.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Aggregate {
    /// The mean.
    pub avg: f64,
    /// The lowest.
    pub min: f64,
    /// The highest.
    pub max: f64,
    /// The last.
    pub last: f64,
    /// How many samples (6 for a full minute at 10 s).
    pub count: u16,
}

impl Aggregate {
    /// A minute of one sample of `value`.
    #[must_use]
    pub const fn one(value: f64) -> Self {
        Self {
            avg: value,
            min: value,
            max: value,
            last: value,
            count: 1,
        }
    }

    /// Whether every value is a finite number and the four agree (`min ≤ avg, last ≤ max`).
    #[must_use]
    pub fn is_sound(&self) -> bool {
        [self.avg, self.min, self.max, self.last]
            .iter()
            .all(|v| v.is_finite())
            && self.count > 0
            && self.min <= self.max
            && self.min <= self.avg
            && self.avg <= self.max
            && self.min <= self.last
            && self.last <= self.max
    }
}

/// One sample of a minute: whose, which series, which labels, and the aggregate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricSample {
    /// The workspace it belongs to (a node that runs several workspaces' workloads ships them in
    /// one batch).
    pub workspace: WorkspaceId,
    /// The series (`proc_cpu_percent`).
    pub name: String,
    /// Its labels (`resource`, `replica`, `mount`).
    pub labels: BTreeMap<String, String>,
    /// The minute's aggregate.
    pub value: Aggregate,
}

/// One minute from one collector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricBatch {
    /// The node it came from, when it came from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The minute (its start, whole seconds, seconds 0).
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// The samples.
    pub samples: Vec<MetricSample>,
}

/// `at` at the start of its minute.
#[must_use]
pub fn minute_of(at: OffsetDateTime) -> OffsetDateTime {
    let seconds = at.unix_timestamp();
    let start = seconds - seconds.rem_euclid(60);
    OffsetDateTime::from_unix_timestamp(start).unwrap_or(at)
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::{Aggregate, minute_of};

    #[test]
    fn a_minute_starts_at_its_second_zero() {
        assert_eq!(
            minute_of(datetime!(2026-11-23 10:15:42.5 UTC)),
            datetime!(2026-11-23 10:15:00 UTC)
        );
        assert_eq!(
            minute_of(datetime!(2026-11-23 10:15:00 UTC)),
            datetime!(2026-11-23 10:15:00 UTC)
        );
    }

    #[test]
    fn an_aggregate_is_sound_only_when_its_values_agree() {
        assert!(Aggregate::one(3.0).is_sound());
        let bad = Aggregate {
            avg: 5.0,
            min: 1.0,
            max: 4.0,
            last: 2.0,
            count: 6,
        };
        assert!(!bad.is_sound());
        assert!(
            !Aggregate {
                count: 0,
                ..Aggregate::one(1.0)
            }
            .is_sound()
        );
        assert!(!Aggregate::one(f64::NAN).is_sound());
    }
}
