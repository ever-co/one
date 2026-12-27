//! Reading metrics back (spec 037 decision 17): one series, label matchers, a time range, a step,
//! an aggregate and the labels to group by. [`evaluate`] is the reference meaning every store
//! keeps (the conformance scenarios hold them to it):
//!
//! 1. **Over time**, a series' minutes inside one step bucket combine by the aggregate: `avg` and
//!    `sum` by the count-weighted mean, `min` by the lowest `min`, `max` by the highest `max`,
//!    `last` by the latest minute's `last`, `p95` by the 95th percentile of the minutes' `avg`.
//! 2. **Across series** of one group (the same values of `group_by`), the bucket's values combine:
//!    `sum` adds them, `min` and `max` take the extreme, `avg`, `last` and `p95` take the mean.
//!
//! A bucket without data has no point. Buckets start at multiples of the step since the epoch.

use std::collections::BTreeMap;

use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

use crate::batch::Aggregate;

/// How values combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Agg {
    /// The mean.
    #[default]
    Avg,
    /// The lowest.
    Min,
    /// The highest.
    Max,
    /// The total across series (a mean over time).
    Sum,
    /// The latest.
    Last,
    /// The 95th percentile of the minutes.
    P95,
}

/// How a matcher compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchOp {
    /// The label has this value.
    #[default]
    Eq,
    /// The label has another value, or none.
    Ne,
}

/// One condition on a label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Matcher {
    /// The label.
    pub label: String,
    /// How it compares.
    #[serde(default)]
    pub op: MatchOp,
    /// The value.
    pub value: String,
}

impl Matcher {
    /// `label = value`.
    #[must_use]
    pub fn eq(label: &str, value: &str) -> Self {
        Self {
            label: label.to_owned(),
            op: MatchOp::Eq,
            value: value.to_owned(),
        }
    }

    /// Whether a series with `labels` passes.
    #[must_use]
    pub fn matches(&self, labels: &BTreeMap<String, String>) -> bool {
        let value = labels.get(&self.label).map(String::as_str);
        match self.op {
            MatchOp::Eq => value == Some(self.value.as_str()),
            MatchOp::Ne => value != Some(self.value.as_str()),
        }
    }
}

/// The step a range gets when the query names none: 60 s up to 6 hours, 5 minutes up to 2 days,
/// 1 hour beyond.
#[must_use]
pub fn auto_step(from: OffsetDateTime, to: OffsetDateTime) -> u32 {
    let span = to - from;
    if span <= Duration::hours(6) {
        60
    } else if span <= Duration::days(2) {
        300
    } else {
        3600
    }
}

/// The longest range a query reads (the 1-hour data's retention).
pub const MAX_RANGE_DAYS: i64 = 400;

/// At most this many points per series in one answer.
pub const MAX_POINTS: i64 = 11_000;

/// A query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricQuery {
    /// Whose metrics: a store never answers with another workspace's series.
    pub workspace: WorkspaceId,
    /// The series (`proc_cpu_percent`).
    pub series: String,
    /// Conditions on its labels.
    #[serde(default)]
    pub matchers: Vec<Matcher>,
    /// From (inclusive).
    #[serde(with = "time::serde::rfc3339")]
    pub from: OffsetDateTime,
    /// To (exclusive).
    #[serde(with = "time::serde::rfc3339")]
    pub to: OffsetDateTime,
    /// The step in seconds, a multiple of 60; [`auto_step`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    /// How values combine.
    #[serde(default)]
    pub agg: Agg,
    /// The labels whose values make a group; none: one series for everything that matched.
    #[serde(default)]
    pub group_by: Vec<String>,
}

impl MetricQuery {
    /// The step it is read at.
    #[must_use]
    pub fn step(&self) -> u32 {
        self.step.unwrap_or_else(|| auto_step(self.from, self.to))
    }

    /// Refuses what no store answers: an empty or reversed range, one longer than 400 days, a
    /// step that is not a whole number of minutes, too many points, unknown series or labels.
    ///
    /// # Errors
    /// `invalid`, naming the first problem.
    pub fn validate(&self) -> Result<(), OneError> {
        if self.from >= self.to {
            return Err(OneError::invalid(
                "invalid-range: `from` is not before `to`",
            ));
        }
        if self.to - self.from > Duration::days(MAX_RANGE_DAYS) {
            return Err(OneError::invalid(format!(
                "invalid-range: at most {MAX_RANGE_DAYS} days"
            )));
        }
        let step = self.step();
        if step == 0 || !step.is_multiple_of(60) || step > 86_400 {
            return Err(OneError::invalid(
                "invalid-step: a whole number of minutes, at most a day",
            ));
        }
        if (self.to - self.from).whole_seconds() / i64::from(step) > MAX_POINTS {
            return Err(OneError::invalid(format!(
                "too-many-points: at most {MAX_POINTS} per series; widen the step"
            )));
        }
        let known = |label: &str| {
            crate::catalogue::LABELS.contains(&label)
                || crate::catalogue::is_app_series(&self.series)
        };
        if crate::catalogue::series(&self.series).is_none()
            && !crate::catalogue::is_app_series(&self.series)
        {
            return Err(OneError::invalid(format!(
                "unknown-series: `{}` is not in the catalogue",
                self.series
            )));
        }
        if let Some(label) = self
            .matchers
            .iter()
            .map(|m| m.label.as_str())
            .chain(self.group_by.iter().map(String::as_str))
            .find(|l| !known(l))
        {
            return Err(OneError::invalid(format!(
                "unknown-label: `{label}` is not a label"
            )));
        }
        Ok(())
    }

    /// The start of the bucket `at` falls in.
    #[must_use]
    pub fn bucket_of(&self, at: OffsetDateTime) -> OffsetDateTime {
        let step = i64::from(self.step());
        let seconds = at.unix_timestamp();
        OffsetDateTime::from_unix_timestamp(seconds - seconds.rem_euclid(step)).unwrap_or(at)
    }
}

/// One point of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    /// The bucket's start.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// Its value.
    pub value: f64,
}

/// One series of an answer: its group's labels and its points, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultSeries {
    /// The `group_by` labels' values (labels a series lacks are absent).
    pub labels: BTreeMap<String, String>,
    /// The points.
    pub points: Vec<Point>,
}

/// An answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    /// The step it was read at.
    pub step: u32,
    /// The series, by their labels.
    pub series: Vec<ResultSeries>,
}

/// One stored minute of one series, as [`evaluate`] reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMinute {
    /// The series' labels.
    pub labels: BTreeMap<String, String>,
    /// The minute.
    pub at: OffsetDateTime,
    /// Its aggregate.
    pub value: Aggregate,
}

/// The value of one series' minutes inside one bucket (rule 1 of the module's meaning).
fn over_time(agg: Agg, minutes: &mut [(OffsetDateTime, Aggregate)]) -> Option<f64> {
    if minutes.is_empty() {
        return None;
    }
    minutes.sort_by_key(|(at, _)| *at);
    Some(match agg {
        Agg::Avg | Agg::Sum => {
            let count: f64 = minutes.iter().map(|(_, a)| f64::from(a.count)).sum();
            minutes
                .iter()
                .map(|(_, a)| a.avg * f64::from(a.count))
                .sum::<f64>()
                / count
        }
        Agg::Min => minutes
            .iter()
            .map(|(_, a)| a.min)
            .fold(f64::INFINITY, f64::min),
        Agg::Max => minutes
            .iter()
            .map(|(_, a)| a.max)
            .fold(f64::NEG_INFINITY, f64::max),
        Agg::Last => minutes.last().map_or(f64::NAN, |(_, a)| a.last),
        Agg::P95 => {
            let mut avgs: Vec<f64> = minutes.iter().map(|(_, a)| a.avg).collect();
            percentile(&mut avgs, 0.95)
        }
    })
}

/// The `q` quantile of `values` (nearest rank).
#[must_use]
pub fn percentile(values: &mut [f64], q: f64) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.sort_by(f64::total_cmp);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a rank inside a short list"
    )]
    let rank = ((q * values.len() as f64).ceil() as usize).clamp(1, values.len());
    values[rank - 1]
}

/// The values of one group's series in one bucket (rule 2).
fn across_series(agg: Agg, values: &[f64]) -> f64 {
    match agg {
        Agg::Sum => values.iter().sum(),
        Agg::Min => values.iter().copied().fold(f64::INFINITY, f64::min),
        Agg::Max => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        #[allow(clippy::cast_precision_loss, reason = "a count of series")]
        Agg::Avg | Agg::Last | Agg::P95 => values.iter().sum::<f64>() / values.len() as f64,
    }
}

/// The reference answer to `query` over `minutes` (already the query's workspace and series):
/// the meaning every store keeps.
#[must_use]
pub fn evaluate(query: &MetricQuery, minutes: &[StoredMinute]) -> QueryResult {
    // series (by full labels) → bucket → its minutes
    type Buckets = BTreeMap<OffsetDateTime, Vec<(OffsetDateTime, Aggregate)>>;
    let mut by_series: BTreeMap<&BTreeMap<String, String>, Buckets> = BTreeMap::new();
    for m in minutes {
        if m.at < query.from || m.at >= query.to {
            continue;
        }
        if !query
            .matchers
            .iter()
            .all(|matcher| matcher.matches(&m.labels))
        {
            continue;
        }
        by_series
            .entry(&m.labels)
            .or_default()
            .entry(query.bucket_of(m.at))
            .or_default()
            .push((m.at, m.value));
    }
    // group (by the group_by labels) → bucket → each series' value
    let mut groups: BTreeMap<BTreeMap<String, String>, BTreeMap<OffsetDateTime, Vec<f64>>> =
        BTreeMap::new();
    for (labels, buckets) in by_series {
        let key: BTreeMap<String, String> = query
            .group_by
            .iter()
            .filter_map(|l| labels.get(l).map(|v| (l.clone(), v.clone())))
            .collect();
        let group = groups.entry(key).or_default();
        for (bucket, mut minutes) in buckets {
            if let Some(v) = over_time(query.agg, &mut minutes) {
                group.entry(bucket).or_default().push(v);
            }
        }
    }
    QueryResult {
        step: query.step(),
        series: groups
            .into_iter()
            .map(|(labels, buckets)| ResultSeries {
                labels,
                points: buckets
                    .into_iter()
                    .map(|(at, values)| Point {
                        at,
                        value: across_series(query.agg, &values),
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::WorkspaceId;
    use time::Duration;
    use time::macros::datetime;

    use super::{Agg, Matcher, MetricQuery, StoredMinute, auto_step, evaluate, percentile};
    use crate::batch::Aggregate;

    fn query(agg: Agg, step: u32, group_by: &[&str]) -> MetricQuery {
        MetricQuery {
            workspace: WorkspaceId::new(),
            series: "proc_cpu_percent".into(),
            matchers: Vec::new(),
            from: datetime!(2026-11-23 10:00 UTC),
            to: datetime!(2026-11-23 10:06 UTC),
            step: Some(step),
            agg,
            group_by: group_by.iter().map(|l| (*l).to_owned()).collect(),
        }
    }

    fn minute(resource: &str, at_min: i64, value: Aggregate) -> StoredMinute {
        StoredMinute {
            labels: BTreeMap::from([("resource".to_owned(), resource.to_owned())]),
            at: datetime!(2026-11-23 10:00 UTC) + Duration::minutes(at_min),
            value,
        }
    }

    fn agg(avg: f64, min: f64, max: f64, last: f64, count: u16) -> Aggregate {
        Aggregate {
            avg,
            min,
            max,
            last,
            count,
        }
    }

    #[test]
    fn the_step_follows_the_range() {
        let at = datetime!(2026-11-23 00:00 UTC);
        assert_eq!(auto_step(at, at + Duration::hours(6)), 60);
        assert_eq!(auto_step(at, at + Duration::hours(7)), 300);
        assert_eq!(auto_step(at, at + Duration::days(2)), 300);
        assert_eq!(auto_step(at, at + Duration::days(3)), 3600);
    }

    #[test]
    fn a_query_is_refused_before_any_store_reads() {
        let ok = query(Agg::Avg, 60, &["resource"]);
        assert!(ok.validate().is_ok());
        let mut reversed = ok.clone();
        reversed.to = reversed.from;
        assert!(reversed.validate().is_err());
        let mut step = ok.clone();
        step.step = Some(90);
        assert!(step.validate().is_err());
        let mut series = ok.clone();
        series.series = "cpu".into();
        assert!(series.validate().is_err());
        let mut label = ok.clone();
        label.group_by = vec!["colour".into()];
        assert!(label.validate().is_err());
        let mut long = ok;
        long.to = long.from + Duration::days(401);
        long.step = Some(3600);
        assert!(long.validate().is_err());
    }

    #[test]
    fn minutes_combine_over_time_by_the_aggregate() {
        let minutes = [
            minute("a", 0, agg(10.0, 5.0, 20.0, 12.0, 6)),
            minute("a", 1, agg(40.0, 30.0, 50.0, 35.0, 2)),
            minute("a", 2, agg(30.0, 25.0, 31.0, 30.0, 4)),
        ];
        let value = |agg: Agg| evaluate(&query(agg, 180, &[]), &minutes).series[0].points[0].value;
        // (10×6 + 40×2 + 30×4) / 12
        assert!((value(Agg::Avg) - 260.0 / 12.0).abs() < 1e-9);
        assert!((value(Agg::Min) - 5.0).abs() < 1e-9);
        assert!((value(Agg::Max) - 50.0).abs() < 1e-9);
        assert!((value(Agg::Last) - 30.0).abs() < 1e-9);
        assert!((value(Agg::P95) - 40.0).abs() < 1e-9);
        let points = evaluate(&query(Agg::Avg, 60, &[]), &minutes).series[0]
            .points
            .clone();
        assert_eq!(points.len(), 3, "one point per minute at a 60-s step");
    }

    #[test]
    fn series_combine_by_group() {
        let minutes = [
            minute("a", 0, Aggregate::one(10.0)),
            minute("b", 0, Aggregate::one(30.0)),
            minute("b", 4, Aggregate::one(50.0)),
        ];
        let all = evaluate(&query(Agg::Sum, 60, &[]), &minutes);
        assert_eq!(all.series.len(), 1);
        assert!(all.series[0].labels.is_empty());
        assert!((all.series[0].points[0].value - 40.0).abs() < 1e-9);
        assert_eq!(
            all.series[0].points.len(),
            2,
            "no point for the empty buckets"
        );
        let mean = evaluate(&query(Agg::Avg, 60, &[]), &minutes);
        assert!((mean.series[0].points[0].value - 20.0).abs() < 1e-9);
        let each = evaluate(&query(Agg::Avg, 60, &["resource"]), &minutes);
        assert_eq!(each.series.len(), 2);
        assert_eq!(each.series[1].labels["resource"], "b");
        let mut only_a = query(Agg::Avg, 60, &[]);
        only_a.matchers = vec![Matcher::eq("resource", "a")];
        let a = evaluate(&only_a, &minutes);
        assert!((a.series[0].points[0].value - 10.0).abs() < 1e-9);
        assert_eq!(a.series[0].points.len(), 1);
    }

    #[test]
    fn a_minute_outside_the_range_is_not_read() {
        let mut q = query(Agg::Avg, 60, &[]);
        q.to = datetime!(2026-11-23 10:02 UTC);
        let minutes = [
            minute("a", 1, Aggregate::one(1.0)),
            minute("a", 2, Aggregate::one(2.0)),
        ];
        assert_eq!(evaluate(&q, &minutes).series[0].points.len(), 1);
    }

    #[test]
    fn the_percentile_takes_the_nearest_rank() {
        let mut values: Vec<f64> = (1..=20).map(f64::from).collect();
        assert!((percentile(&mut values, 0.95) - 19.0).abs() < 1e-9);
        assert!(percentile(&mut [], 0.95).is_nan());
    }
}
