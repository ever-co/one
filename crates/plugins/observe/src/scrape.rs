//! `GET /v1/observe/prometheus` (spec 037 / H16 decision 22): the caller's workspace's
//! series in the Prometheus text format, each at its newest minute's mean, for a team's own
//! Prometheus to scrape with an API key holding `observe:read`. At most [`MAX_SERIES`] series;
//! past that the answer says it was cut.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::{Router, routing::get};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_metrics_api::{Agg, MetricQuery, MetricsStore};
use ever_one_tenancy::Access;
use time::OffsetDateTime;

use crate::Deps;

/// The most series one scrape answers with.
pub(crate) const MAX_SERIES: usize = 50_000;

/// How far back a series' newest minute is looked for.
const LOOK_BACK: time::Duration = time::Duration::minutes(10);

/// The route, under `/v1/observe`.
pub(crate) fn routes() -> Router<Deps> {
    Router::new().route("/prometheus", get(scrape))
}

/// `value` escaped for a label value of the text format.
fn escaped(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// The text format of `workspace`'s series at `now`.
///
/// # Errors
/// The store's failures.
pub(crate) async fn exposition(
    store: &dyn MetricsStore,
    workspace: WorkspaceId,
    now: OffsetDateTime,
) -> Result<String, OneError> {
    let mut names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let listed = store.series(workspace, None, &[]).await?;
    let cut = listed.len() > MAX_SERIES;
    for s in listed.into_iter().take(MAX_SERIES) {
        names
            .entry(s.name)
            .or_default()
            .extend(s.labels.into_keys());
    }
    let mut out = String::new();
    for (name, keys) in names {
        let query = MetricQuery {
            workspace,
            series: name.clone(),
            matchers: Vec::new(),
            from: ever_one_metrics_api::batch::minute_of(now - LOOK_BACK),
            to: now,
            step: Some(60),
            agg: Agg::Avg,
            group_by: keys.into_iter().collect(),
        };
        let result = store.query(&query).await?;
        if result.series.is_empty() {
            continue;
        }
        let _ = writeln!(out, "# TYPE {name} gauge");
        for series in result.series {
            let Some(point) = series.points.last() else {
                continue;
            };
            let labels = series
                .labels
                .iter()
                .map(|(k, v)| format!("{k}=\"{}\"", escaped(v)))
                .collect::<Vec<_>>()
                .join(",");
            let at = point.at.unix_timestamp() * 1_000;
            if labels.is_empty() {
                let _ = writeln!(out, "{name} {} {at}", point.value);
            } else {
                let _ = writeln!(out, "{name}{{{labels}}} {} {at}", point.value);
            }
        }
    }
    if cut {
        let _ = writeln!(out, "# cut at {MAX_SERIES} series");
    }
    Ok(out)
}

async fn scrape(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Response> {
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, &p, "observe:read").await?;
    let store = deps
        .stores
        .get()
        .ok_or_else(|| OneError::NotConfigured("no metrics store".into()))?;
    let text = exposition(store.as_ref(), access.workspace, OffsetDateTime::now_utc()).await?;
    Ok((
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::WorkspaceId;
    use ever_one_metrics_api::{Aggregate, MetricBatch, MetricSample, MetricsStore, Unlimited};
    use time::OffsetDateTime;

    use super::{escaped, exposition};
    use crate::test_store::Minutes;

    #[test]
    fn a_label_value_is_escaped() {
        assert_eq!(escaped("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[tokio::test]
    async fn every_series_shows_its_newest_minute() {
        let store = Minutes::default();
        let ws = WorkspaceId::new();
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_100).unwrap();
        let minute = |at: i64, name: &str, labels: &[(&str, &str)], v: f64| MetricBatch {
            node: None,
            at: OffsetDateTime::from_unix_timestamp(at).unwrap(),
            samples: vec![MetricSample {
                workspace: ws,
                name: name.into(),
                labels: labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect::<BTreeMap<_, _>>(),
                value: Aggregate::one(v),
            }],
        };
        for batch in [
            minute(1_699_999_980, "proc_pids", &[("resource", "res_\"1")], 3.0),
            minute(1_700_000_040, "proc_pids", &[("resource", "res_\"1")], 4.0),
            minute(1_700_000_040, "node_load1", &[], 0.5),
        ] {
            store.write(&batch, &Unlimited).await.unwrap();
        }
        let text = exposition(&store, ws, now).await.unwrap();
        assert_eq!(
            text,
            "# TYPE node_load1 gauge\nnode_load1 0.5 1700000040000\n\
             # TYPE proc_pids gauge\nproc_pids{resource=\"res_\\\"1\"} 4 1700000040000\n"
        );
    }
}
