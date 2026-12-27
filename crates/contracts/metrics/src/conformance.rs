//! `metrics` conformance (spec 037 decision 17): the scenarios every [`MetricsStore`] passes,
//! against `metrics-fake` in unit CI, against the `pg` store on real Postgres and `metrics-prom`
//! against Prometheus and `VictoriaMetrics` in their CI services.
//!
//! A store's test expands [`metrics_store_conformance!`](crate::metrics_store_conformance) with a
//! future that gives a fresh store, or `None` to skip (no database here); it generates one test per
//! scenario. Each scenario writes into a workspace of its own, a few minutes in the past, so stores
//! that share a database run them side by side. A scenario answers `Err(why)`.

use std::collections::BTreeMap;

use ever_one_core::WorkspaceId;
use time::{Duration, OffsetDateTime};

use crate::batch::{Aggregate, MetricBatch, MetricSample, minute_of};
use crate::query::{Agg, Matcher, MetricQuery, Point, QueryResult};
use crate::{FixedQuota, MetricsStore, Unlimited};

/// What a scenario failed with.
pub type Outcome = Result<(), String>;

/// The minute `minutes_ago` minutes before the current one.
#[must_use]
pub fn minutes_ago(minutes_ago: i64) -> OffsetDateTime {
    minute_of(OffsetDateTime::now_utc()) - Duration::minutes(minutes_ago)
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn sample(
    workspace: WorkspaceId,
    name: &str,
    pairs: &[(&str, &str)],
    value: Aggregate,
) -> MetricSample {
    MetricSample {
        workspace,
        name: name.to_owned(),
        labels: labels(pairs),
        value,
    }
}

fn batch(at: OffsetDateTime, samples: Vec<MetricSample>) -> MetricBatch {
    MetricBatch {
        node: Some("srv_conformance".into()),
        at,
        samples,
    }
}

fn query(
    workspace: WorkspaceId,
    series: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> MetricQuery {
    MetricQuery {
        workspace,
        series: series.to_owned(),
        matchers: Vec::new(),
        from,
        to,
        step: Some(60),
        agg: Agg::Avg,
        group_by: Vec::new(),
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * b.abs().max(1.0)
}

fn points(result: &QueryResult, series: usize) -> Result<&[Point], String> {
    result
        .series
        .get(series)
        .map(|s| s.points.as_slice())
        .ok_or_else(|| format!("no series {series} in {result:?}"))
}

/// A written minute reads back as one point of its value.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn a_minute_reads_back(store: &dyn MetricsStore) -> Outcome {
    let ws = WorkspaceId::new();
    let at = minutes_ago(5);
    let written = store
        .write(
            &batch(
                at,
                vec![sample(
                    ws,
                    "proc_cpu_percent",
                    &[("resource", "res_web"), ("replica", "0")],
                    Aggregate::one(42.5),
                )],
            ),
            &Unlimited,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    if written.accepted != 1 {
        return Err(format!("{}: accepted {written:?}", store.kind()));
    }
    let result = store
        .query(&query(
            ws,
            "proc_cpu_percent",
            at,
            at + Duration::minutes(1),
        ))
        .await
        .map_err(|e| format!("{}: query: {e}", store.kind()))?;
    let p = points(&result, 0)?;
    if p.len() != 1 || p[0].at != at || !close(p[0].value, 42.5) {
        return Err(format!("{}: read back {result:?}", store.kind()));
    }
    Ok(())
}

/// Minutes inside one step combine by the aggregate: the count-weighted mean, the lowest `min`,
/// the highest `max`, the latest `last`.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn minutes_combine_by_the_aggregate(store: &dyn MetricsStore) -> Outcome {
    let ws = WorkspaceId::new();
    // Three minutes of one 3-minute bucket: start at a multiple of 180 s.
    let anchor = minutes_ago(30);
    let start = anchor - Duration::seconds(anchor.unix_timestamp().rem_euclid(180));
    let values = [
        Aggregate {
            avg: 10.0,
            min: 5.0,
            max: 20.0,
            last: 12.0,
            count: 6,
        },
        Aggregate {
            avg: 40.0,
            min: 30.0,
            max: 50.0,
            last: 35.0,
            count: 2,
        },
        Aggregate {
            avg: 30.0,
            min: 25.0,
            max: 31.0,
            last: 30.0,
            count: 4,
        },
    ];
    for (i, v) in values.iter().enumerate() {
        let at = start + Duration::minutes(i64::try_from(i).unwrap_or(0));
        store
            .write(
                &batch(
                    at,
                    vec![sample(ws, "node_cpu_percent", &[("node", "srv_1")], *v)],
                ),
                &Unlimited,
            )
            .await
            .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    }
    for (agg, want) in [
        (Agg::Avg, 260.0 / 12.0),
        (Agg::Min, 5.0),
        (Agg::Max, 50.0),
        (Agg::Last, 30.0),
    ] {
        let mut q = query(ws, "node_cpu_percent", start, start + Duration::minutes(3));
        q.step = Some(180);
        q.agg = agg;
        let result = store
            .query(&q)
            .await
            .map_err(|e| format!("{}: query {agg:?}: {e}", store.kind()))?;
        let p = points(&result, 0)?;
        if p.len() != 1 || !close(p[0].value, want) {
            return Err(format!(
                "{}: {agg:?} over a 3-minute bucket is {result:?}, not {want}",
                store.kind()
            ));
        }
    }
    Ok(())
}

/// Matchers keep one series; `group_by` splits; no `group_by` folds everything into one series.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn matchers_and_groups(store: &dyn MetricsStore) -> Outcome {
    let ws = WorkspaceId::new();
    let at = minutes_ago(8);
    store
        .write(
            &batch(
                at,
                vec![
                    sample(
                        ws,
                        "proc_memory_bytes",
                        &[("resource", "res_a")],
                        Aggregate::one(100.0),
                    ),
                    sample(
                        ws,
                        "proc_memory_bytes",
                        &[("resource", "res_b")],
                        Aggregate::one(300.0),
                    ),
                ],
            ),
            &Unlimited,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    let range = (at, at + Duration::minutes(1));
    let mut sum = query(ws, "proc_memory_bytes", range.0, range.1);
    sum.agg = Agg::Sum;
    let total = store
        .query(&sum)
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    if total.series.len() != 1 || !close(points(&total, 0)?[0].value, 400.0) {
        return Err(format!("{}: the sum is {total:?}", store.kind()));
    }
    let mut each = query(ws, "proc_memory_bytes", range.0, range.1);
    each.group_by = vec!["resource".into()];
    let split = store
        .query(&each)
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    let found: Vec<(Option<&String>, f64)> = split
        .series
        .iter()
        .map(|s| {
            (
                s.labels.get("resource"),
                s.points.first().map_or(f64::NAN, |p| p.value),
            )
        })
        .collect();
    if split.series.len() != 2
        || !found
            .iter()
            .any(|(r, v)| r.is_some_and(|r| r == "res_a") && close(*v, 100.0))
        || !found
            .iter()
            .any(|(r, v)| r.is_some_and(|r| r == "res_b") && close(*v, 300.0))
    {
        return Err(format!("{}: grouped by resource: {split:?}", store.kind()));
    }
    let mut only = query(ws, "proc_memory_bytes", range.0, range.1);
    only.matchers = vec![Matcher::eq("resource", "res_b")];
    let b = store
        .query(&only)
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    if b.series.len() != 1 || !close(points(&b, 0)?[0].value, 300.0) {
        return Err(format!("{}: resource = res_b: {b:?}", store.kind()));
    }
    Ok(())
}

/// A workspace never reads another's series, even of the same name and labels.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn workspaces_never_mix(store: &dyn MetricsStore) -> Outcome {
    let (mine, theirs) = (WorkspaceId::new(), WorkspaceId::new());
    let at = minutes_ago(6);
    let pairs = [("resource", "res_same")];
    store
        .write(
            &batch(
                at,
                vec![
                    sample(mine, "proc_pids", &pairs, Aggregate::one(7.0)),
                    sample(theirs, "proc_pids", &pairs, Aggregate::one(900.0)),
                ],
            ),
            &Unlimited,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    let mut q = query(mine, "proc_pids", at, at + Duration::minutes(1));
    q.agg = Agg::Sum;
    let result = store
        .query(&q)
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    if result.series.len() != 1 || !close(points(&result, 0)?[0].value, 7.0) {
        return Err(format!(
            "{}: another workspace's value leaked: {result:?}",
            store.kind()
        ));
    }
    let listed = store
        .series(mine, None, &[])
        .await
        .map_err(|e| format!("{}: series: {e}", store.kind()))?;
    if listed.len() != 1 {
        return Err(format!(
            "{}: series of one workspace: {listed:?}",
            store.kind()
        ));
    }
    Ok(())
}

/// A series the catalogue does not hold, a label its series does not allow and an unsound
/// aggregate are refused, and nothing of them is stored; the control sample beside them is kept.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn the_catalogue_is_closed(store: &dyn MetricsStore) -> Outcome {
    let ws = WorkspaceId::new();
    let at = minutes_ago(7);
    let unsound = Aggregate {
        avg: 9.0,
        min: 1.0,
        max: 2.0,
        last: 1.0,
        count: 6,
    };
    let outcome = store
        .write(
            &batch(
                at,
                vec![
                    sample(ws, "cpu_usage", &[], Aggregate::one(1.0)),
                    sample(
                        ws,
                        "node_cpu_percent",
                        &[("mount", "/")],
                        Aggregate::one(1.0),
                    ),
                    sample(ws, "node_load1", &[], unsound),
                    sample(ws, "node_load1", &[("node", "srv_1")], Aggregate::one(0.5)),
                ],
            ),
            &Unlimited,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    if outcome.refused != 3 || outcome.accepted != 1 {
        return Err(format!(
            "{}: {outcome:?}, not 3 refused and 1 kept",
            store.kind()
        ));
    }
    let listed = store
        .series(ws, None, &[])
        .await
        .map_err(|e| format!("{}: series: {e}", store.kind()))?;
    if listed.len() != 1 || listed[0].name != "node_load1" {
        return Err(format!("{}: stored {listed:?}", store.kind()));
    }
    Ok(())
}

/// Past the quota, samples of new series are dropped and counted, while series the workspace has
/// keep being written.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn the_quota_drops_new_series(store: &dyn MetricsStore) -> Outcome {
    let ws = WorkspaceId::new();
    let first = minutes_ago(12);
    let quota = FixedQuota(2);
    let s = |replica: &str, v: f64| {
        sample(
            ws,
            "proc_cpu_cores",
            &[("replica", replica)],
            Aggregate::one(v),
        )
    };
    let outcome = store
        .write(
            &batch(first, vec![s("0", 0.1), s("1", 0.2), s("2", 0.3)]),
            &quota,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    if outcome.accepted != 2 || outcome.over_quota != 1 {
        return Err(format!("{}: first minute {outcome:?}", store.kind()));
    }
    let next = store
        .write(
            &batch(
                first + Duration::minutes(1),
                vec![s("0", 0.4), s("1", 0.5), s("3", 0.6)],
            ),
            &quota,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    if next.accepted != 2 || next.over_quota != 1 {
        return Err(format!("{}: second minute {next:?}", store.kind()));
    }
    let listed = store
        .series(ws, Some("proc_cpu_cores"), &[])
        .await
        .map_err(|e| format!("{}: series: {e}", store.kind()))?;
    if listed.len() != 2 {
        return Err(format!(
            "{}: {} series kept, not 2",
            store.kind(),
            listed.len()
        ));
    }
    Ok(())
}

/// A minute written twice keeps the second write.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn a_rewritten_minute_keeps_the_second(store: &dyn MetricsStore) -> Outcome {
    let ws = WorkspaceId::new();
    let at = minutes_ago(9);
    for v in [1.0, 2.0] {
        store
            .write(
                &batch(at, vec![sample(ws, "proc_pids", &[], Aggregate::one(v))]),
                &Unlimited,
            )
            .await
            .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    }
    let result = store
        .query(&query(ws, "proc_pids", at, at + Duration::minutes(1)))
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    let p = points(&result, 0)?;
    if p.len() != 1 || !close(p[0].value, 2.0) {
        return Err(format!("{}: {result:?}", store.kind()));
    }
    Ok(())
}

/// Removing a workspace removes its series and nothing of another's.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn deleting_a_workspace_removes_only_its_series(store: &dyn MetricsStore) -> Outcome {
    let (gone, kept) = (WorkspaceId::new(), WorkspaceId::new());
    let at = minutes_ago(10);
    store
        .write(
            &batch(
                at,
                vec![
                    sample(
                        gone,
                        "volume_used_bytes",
                        &[("resource", "res_v")],
                        Aggregate::one(1.0),
                    ),
                    sample(gone, "proc_pids", &[], Aggregate::one(1.0)),
                    sample(kept, "proc_pids", &[], Aggregate::one(1.0)),
                ],
            ),
            &Unlimited,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    let removed = store
        .delete_workspace(gone)
        .await
        .map_err(|e| format!("{}: delete: {e}", store.kind()))?;
    if removed != 2 {
        return Err(format!("{}: removed {removed} series, not 2", store.kind()));
    }
    let left = store
        .series(gone, None, &[])
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    let other = store
        .series(kept, None, &[])
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    if !left.is_empty() || other.len() != 1 {
        return Err(format!("{}: left {left:?}, other {other:?}", store.kind()));
    }
    Ok(())
}

/// An app's own series (`app_…`, decision 16) are kept with their own labels.
///
/// # Errors
/// Why the store failed the scenario.
pub async fn an_apps_series_is_kept(store: &dyn MetricsStore) -> Outcome {
    let ws = WorkspaceId::new();
    let at = minutes_ago(11);
    let outcome = store
        .write(
            &batch(
                at,
                vec![sample(
                    ws,
                    "app_jobs_queued",
                    &[("queue", "mail"), ("resource", "res_worker")],
                    Aggregate::one(12.0),
                )],
            ),
            &Unlimited,
        )
        .await
        .map_err(|e| format!("{}: write: {e}", store.kind()))?;
    if outcome.accepted != 1 {
        return Err(format!("{}: {outcome:?}", store.kind()));
    }
    let mut q = query(ws, "app_jobs_queued", at, at + Duration::minutes(1));
    q.matchers = vec![Matcher::eq("queue", "mail")];
    let result = store
        .query(&q)
        .await
        .map_err(|e| format!("{}: {e}", store.kind()))?;
    if result.series.len() != 1 || !close(points(&result, 0)?[0].value, 12.0) {
        return Err(format!("{}: {result:?}", store.kind()));
    }
    Ok(())
}

/// Every scenario, one test each, for the store the factory makes, with what must live as long as
/// it (a test's whole app, or `()`), dropped after the scenario:
///
/// ```ignore
/// ever_one_metrics_api::metrics_store_conformance!(async { Some((FakeStore::new(), ())) });
/// ```
///
/// On a multi-thread runtime: a test app closes its connections when it is dropped, which only
/// that runtime lets it wait for (the server's e2e refuses to make one on any other).
#[macro_export]
macro_rules! metrics_store_conformance {
    ($factory:expr) => {
        mod metrics_store_conformance {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            macro_rules! scenario {
                ($name:ident) => {
                    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                    async fn $name() {
                        let Some((store, _keep)) = $factory.await else {
                            ::std::eprintln!("metrics conformance: no store here; skipping");
                            return;
                        };
                        if let Err(why) = $crate::conformance::$name(&store).await {
                            panic!("{why}");
                        }
                    }
                };
            }

            scenario!(a_minute_reads_back);
            scenario!(minutes_combine_by_the_aggregate);
            scenario!(matchers_and_groups);
            scenario!(workspaces_never_mix);
            scenario!(the_catalogue_is_closed);
            scenario!(the_quota_drops_new_series);
            scenario!(a_rewritten_minute_keeps_the_second);
            scenario!(deleting_a_workspace_removes_only_its_series);
            scenario!(an_apps_series_is_kept);
        }
    };
}
