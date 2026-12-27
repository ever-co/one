//! The Prometheus-compatible store (spec 037 / H16 decision 17): writes by remote write 1.0,
//! reads by the Prometheus HTTP query API, so it works with Prometheus (run with
//! `--web.enable-remote-write-receiver` and `--web.enable-admin-api`) and with `VictoriaMetrics`.
//!
//! One minute of one series is six samples, one per field, of the series' name with its labels
//! and two more: `one_workspace` (whose) and `one_agg` (`avg`, `min`, `max`, `last`, `count`, and
//! `at`, the minute's Unix seconds, which gives a series' newest minute in one query). A query
//! reads the raw minutes of the fields its aggregate needs and answers with the contract's
//! reference meaning ([`evaluate`]), so it agrees with every other store to the digit.
//!
//! A minute written twice keeps the second: the store reads what the minute already has and
//! writes 1 ms later, and reads take each minute's newest sample. Receivers refuse samples older
//! than their head allows (Prometheus: an hour before its newest, unless
//! `out_of_order_time_window` is set); such a write fails as a whole and the caller logs it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_metrics_api::query::{StoredMinute, evaluate};
use ever_one_metrics_api::{
    Agg, Aggregate, MatchOp, Matcher, MetricBatch, MetricQuery, MetricSample, MetricsStore,
    QueryResult, SeriesInfo, SeriesQuota, WriteOutcome, catalogue,
};
use serde_json::Value;
use time::{Duration, OffsetDateTime};

use crate::remote_write::{self, Auth, Series};

/// The label naming a series' workspace.
pub const WORKSPACE: &str = "one_workspace";
/// The label naming which field of the minute a sample holds.
pub const AGG: &str = "one_agg";
/// The fields of a minute, in the order [`fields_of`] gives their values.
const FIELDS: [&str; 6] = ["avg", "min", "max", "last", "count", "at"];
/// How far back a series counts as the workspace's (the `pg` store's 1-minute retention).
const ACTIVE_DAYS: i64 = 14;

/// A series' name and labels.
type Key = (String, BTreeMap<String, String>);

fn upstream(message: impl Display) -> OneError {
    OneError::Upstream {
        service: "metrics-prom".into(),
        message: message.to_string(),
    }
}

fn unix_ms(at: OffsetDateTime) -> i64 {
    i64::try_from(at.unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

fn from_ms(ms: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// A time as the query API takes it: seconds with milliseconds.
fn seconds(at: OffsetDateTime) -> String {
    let ms = unix_ms(at);
    format!("{}.{:03}", ms.div_euclid(1_000), ms.rem_euclid(1_000))
}

/// `value` as a `PromQL` string.
fn quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whether `name` is a label name `PromQL` takes unquoted.
fn label_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The selector of `workspace`'s samples of `field` (a `PromQL` matcher: `="avg"`,
/// `=~"avg|count"`), of `name` when given; `matchers` that select by equality narrow it, the rest
/// are applied after reading.
fn selector(
    workspace: WorkspaceId,
    name: Option<&str>,
    field: &str,
    matchers: &[Matcher],
) -> String {
    let mut parts = Vec::new();
    if let Some(name) = name {
        parts.push(format!("__name__={}", quoted(name)));
    }
    parts.push(format!("{WORKSPACE}={}", quoted(&workspace.to_string())));
    parts.push(format!("{AGG}{field}"));
    for m in matchers {
        if m.op == MatchOp::Eq && !m.value.is_empty() && label_name(&m.label) {
            parts.push(format!("{}={}", m.label, quoted(&m.value)));
        }
    }
    format!("{{{}}}", parts.join(","))
}

/// A result's name, field and own labels (without the store's two).
fn split(
    mut labels: BTreeMap<String, String>,
) -> Option<(String, String, BTreeMap<String, String>)> {
    let name = labels.remove("__name__")?;
    let field = labels.remove(AGG)?;
    labels.remove(WORKSPACE);
    Some((name, field, labels))
}

/// The labels of one result.
fn metric(result: &Value) -> BTreeMap<String, String> {
    result["metric"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// One `[seconds, "value"]` pair.
fn pair(pair: &Value) -> Option<(i64, f64)> {
    let at = pair.get(0)?.as_f64()?;
    let value = pair.get(1)?.as_str()?.parse().ok()?;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "milliseconds since the epoch fit an i64"
    )]
    Some(((at * 1_000.0).round() as i64, value))
}

/// A matrix read: each series' labels and its `(milliseconds, value)` samples.
type Read = Vec<(BTreeMap<String, String>, Vec<(i64, f64)>)>;

/// Each result of a matrix: its labels and its samples.
fn matrix(data: &Value) -> Read {
    data["result"]
        .as_array()
        .map(|results| {
            results
                .iter()
                .map(|r| {
                    let samples = r["values"]
                        .as_array()
                        .map(|values| values.iter().filter_map(pair).collect())
                        .unwrap_or_default();
                    (metric(r), samples)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The minutes of a raw read, each from its newest write, as [`evaluate`] reads them. `agg`
/// says which fields were read: the others take the read one's value.
fn minutes_of(agg: Agg, read: Read) -> Vec<StoredMinute> {
    // (labels, minute) → field → (when written, value)
    type Fields = BTreeMap<String, (i64, f64)>;
    let mut minutes: BTreeMap<(BTreeMap<String, String>, i64), Fields> = BTreeMap::new();
    for (labels, samples) in read {
        let Some((_, field, labels)) = split(labels) else {
            continue;
        };
        for (at, value) in samples {
            let minute = at - at.rem_euclid(60_000);
            let slot = minutes
                .entry((labels.clone(), minute))
                .or_default()
                .entry(field.clone())
                .or_insert((at, value));
            if at >= slot.0 {
                *slot = (at, value);
            }
        }
    }
    minutes
        .into_iter()
        .filter_map(|((labels, minute), fields)| {
            let get = |f: &str| fields.get(f).map(|(_, v)| *v);
            let value = match agg {
                Agg::Avg | Agg::Sum => {
                    let avg = get("avg")?;
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "a count of 10-second samples, clamped"
                    )]
                    let count = get("count")?.clamp(1.0, f64::from(u16::MAX)) as u16;
                    Aggregate {
                        count,
                        ..Aggregate::one(avg)
                    }
                }
                Agg::Min => Aggregate::one(get("min")?),
                Agg::Max => Aggregate::one(get("max")?),
                Agg::Last => Aggregate::one(get("last")?),
                Agg::P95 => Aggregate::one(get("avg")?),
            };
            Some(StoredMinute {
                labels,
                at: from_ms(minute),
                value,
            })
        })
        .collect()
}

/// The values of a minute's fields, in [`FIELDS`]' order.
fn fields_of(value: &Aggregate, at: OffsetDateTime) -> [f64; 6] {
    #[allow(
        clippy::cast_precision_loss,
        reason = "Unix seconds fit a double exactly"
    )]
    let at = at.unix_timestamp() as f64;
    [
        value.avg,
        value.min,
        value.max,
        value.last,
        f64::from(value.count),
        at,
    ]
}

/// The store.
#[derive(Debug, Clone)]
pub struct PromStore {
    client: reqwest::Client,
    base: String,
    auth: Auth,
}

impl PromStore {
    /// A store over the server at `base` (`http://prometheus:9090`).
    #[must_use]
    pub fn new(client: reqwest::Client, base: &str, auth: Auth) -> Self {
        Self {
            client,
            base: base.trim_end_matches('/').to_owned(),
            auth,
        }
    }

    /// Calls the query API at `path` with `form`; the answer's `data`.
    async fn api(&self, path: &str, form: &[(&str, String)]) -> Result<Value, OneError> {
        let request = self.client.post(format!("{}{path}", self.base)).form(form);
        let answer = self
            .auth
            .apply(request)
            .send()
            .await
            .map_err(|e| upstream(e.without_url()))?;
        let status = answer.status();
        let mut body: Value = answer
            .json()
            .await
            .map_err(|e| upstream(format!("{status}: {}", e.without_url())))?;
        if body["status"] != "success" {
            return Err(upstream(format!(
                "{status}: {}",
                body["error"].as_str().unwrap_or("an answer without data")
            )));
        }
        Ok(body["data"].take())
    }

    /// The series `workspace` has had in the last [`ACTIVE_DAYS`] (the index's view).
    async fn held(&self, workspace: WorkspaceId) -> Result<BTreeSet<Key>, OneError> {
        let now = OffsetDateTime::now_utc();
        let data = self
            .api(
                "/api/v1/series",
                &[
                    ("match[]", selector(workspace, None, "=\"count\"", &[])),
                    ("start", seconds(now - Duration::days(ACTIVE_DAYS))),
                    ("end", seconds(now + Duration::hours(1))),
                ],
            )
            .await?;
        Ok(data
            .as_array()
            .map(|sets| {
                sets.iter()
                    .filter_map(|set| {
                        let labels = metric(&serde_json::json!({ "metric": set }));
                        split(labels).map(|(name, _, labels)| (name, labels))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// When each of `workspace`'s series was last written in the minute at `at` (milliseconds).
    async fn written(
        &self,
        workspace: WorkspaceId,
        at: OffsetDateTime,
    ) -> Result<BTreeMap<Key, i64>, OneError> {
        let expr = format!("{}[60000ms]", selector(workspace, None, "=\"count\"", &[]));
        let end = at + Duration::milliseconds(59_999);
        let data = self
            .api("/api/v1/query", &[("query", expr), ("time", seconds(end))])
            .await?;
        let start = unix_ms(at);
        let mut out = BTreeMap::new();
        for (labels, samples) in matrix(&data) {
            let Some((name, _, labels)) = split(labels) else {
                continue;
            };
            if let Some(last) = samples
                .iter()
                .map(|(t, _)| *t)
                .filter(|t| *t >= start)
                .max()
            {
                out.insert((name, labels), last);
            }
        }
        Ok(out)
    }

    /// One workspace's samples as series to write, counting what the quota drops.
    async fn series_of(
        &self,
        workspace: WorkspaceId,
        at: OffsetDateTime,
        samples: Vec<&MetricSample>,
        quota: &dyn SeriesQuota,
        outcome: &mut WriteOutcome,
    ) -> Result<Vec<Series>, OneError> {
        let max = quota.max_series(workspace);
        let mut held = match max {
            Some(_) => Some(self.held(workspace).await?),
            None => None,
        };
        let written = self.written(workspace, at).await?;
        let start = unix_ms(at);
        let mut out = Vec::new();
        for sample in samples {
            let key = (sample.name.clone(), sample.labels.clone());
            if let (Some(max), Some(held)) = (max, held.as_mut())
                && !held.contains(&key)
            {
                if u64::try_from(held.len()).unwrap_or(u64::MAX) >= max {
                    outcome.over_quota += 1;
                    continue;
                }
                held.insert(key.clone());
            }
            let when = written.get(&key).map_or(start, |last| last + 1);
            if when - start >= 60_000 {
                // Rewritten more times than the minute has milliseconds.
                outcome.refused += 1;
                continue;
            }
            for (field, value) in FIELDS.iter().zip(fields_of(&sample.value, at)) {
                let mut labels = sample.labels.clone();
                labels.insert("__name__".into(), sample.name.clone());
                labels.insert(WORKSPACE.into(), workspace.to_string());
                labels.insert(AGG.into(), (*field).into());
                out.push(Series {
                    labels,
                    samples: vec![(when, value)],
                });
            }
            outcome.accepted += 1;
        }
        Ok(out)
    }
}

#[async_trait]
impl MetricsStore for PromStore {
    fn kind(&self) -> &'static str {
        "prometheus"
    }

    async fn write(
        &self,
        batch: &MetricBatch,
        quota: &dyn SeriesQuota,
    ) -> Result<WriteOutcome, OneError> {
        let mut outcome = WriteOutcome::default();
        let mut by_workspace: BTreeMap<WorkspaceId, Vec<&MetricSample>> = BTreeMap::new();
        for sample in &batch.samples {
            // `one_…` labels are the store's own.
            if catalogue::check(&sample.name, &sample.labels).is_err()
                || !sample.value.is_sound()
                || sample.labels.keys().any(|l| l.starts_with("one_"))
            {
                outcome.refused += 1;
                continue;
            }
            by_workspace
                .entry(sample.workspace)
                .or_default()
                .push(sample);
        }
        let mut series = Vec::new();
        for (workspace, samples) in by_workspace {
            series.extend(
                self.series_of(workspace, batch.at, samples, quota, &mut outcome)
                    .await?,
            );
        }
        if !series.is_empty() {
            remote_write::send(
                &self.client,
                &format!("{}/api/v1/write", self.base),
                &self.auth,
                &series,
            )
            .await
            .map_err(upstream)?;
        }
        Ok(outcome)
    }

    async fn query(&self, query: &MetricQuery) -> Result<QueryResult, OneError> {
        query.validate()?;
        let fields = match query.agg {
            Agg::Avg | Agg::Sum => "=~\"avg|count\"",
            Agg::Min => "=\"min\"",
            Agg::Max => "=\"max\"",
            Agg::Last => "=\"last\"",
            Agg::P95 => "=\"avg\"",
        };
        let range = unix_ms(query.to) - unix_ms(query.from);
        let expr = format!(
            "{}[{range}ms]",
            selector(
                query.workspace,
                Some(&query.series),
                fields,
                &query.matchers
            )
        );
        // The range is (from - 1 ms, to - 1 ms]: every minute in [from, to).
        let end = query.to - Duration::milliseconds(1);
        let data = self
            .api("/api/v1/query", &[("query", expr), ("time", seconds(end))])
            .await?;
        Ok(evaluate(query, &minutes_of(query.agg, matrix(&data))))
    }

    async fn series(
        &self,
        workspace: WorkspaceId,
        name: Option<&str>,
        matchers: &[Matcher],
    ) -> Result<Vec<SeriesInfo>, OneError> {
        let names: BTreeSet<String> = match name {
            Some(name) => BTreeSet::from([name.to_owned()]),
            None => self
                .held(workspace)
                .await?
                .into_iter()
                .map(|(n, _)| n)
                .collect(),
        };
        if names.is_empty() {
            return Ok(Vec::new());
        }
        // `max_over_time` drops the name; `label_replace` puts it back.
        let expr = names
            .iter()
            .map(|n| {
                format!(
                    "label_replace(max_over_time({}[{ACTIVE_DAYS}d]), \"__name__\", {}, \"\", \"\")",
                    selector(workspace, Some(n), "=\"at\"", matchers),
                    quoted(n)
                )
            })
            .collect::<Vec<_>>()
            .join(" or ");
        let data = self
            .api(
                "/api/v1/query",
                &[
                    ("query", expr),
                    ("time", seconds(OffsetDateTime::now_utc())),
                ],
            )
            .await?;
        let mut out = Vec::new();
        for result in data["result"].as_array().into_iter().flatten() {
            let mut labels = metric(result);
            let Some(name) = labels.remove("__name__") else {
                continue;
            };
            labels.remove(WORKSPACE);
            labels.remove(AGG);
            if !matchers.iter().all(|m| m.matches(&labels)) {
                continue;
            }
            let Some((_, at)) = pair(&result["value"]) else {
                continue;
            };
            #[allow(clippy::cast_possible_truncation, reason = "Unix seconds")]
            let last_seen = OffsetDateTime::from_unix_timestamp(at as i64)
                .unwrap_or(OffsetDateTime::UNIX_EPOCH);
            out.push(SeriesInfo {
                name,
                labels,
                last_seen,
            });
        }
        out.sort_by(|a, b| (&a.name, &a.labels).cmp(&(&b.name, &b.labels)));
        Ok(out)
    }

    async fn delete_workspace(&self, workspace: WorkspaceId) -> Result<u64, OneError> {
        let gone = u64::try_from(self.series(workspace, None, &[]).await?.len()).unwrap_or(0);
        let all = format!("{{{WORKSPACE}={}}}", quoted(&workspace.to_string()));
        let request = self
            .client
            .post(format!("{}/api/v1/admin/tsdb/delete_series", self.base))
            .form(&[("match[]", all)]);
        let answer = self
            .auth
            .apply(request)
            .send()
            .await
            .map_err(|e| upstream(e.without_url()))?;
        let status = answer.status();
        if !status.is_success() {
            let text: String = answer
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect();
            return Err(upstream(format!("{status}: {text}")));
        }
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_metrics_api::{
        Agg, MatchOp, Matcher, MetricBatch, MetricQuery, MetricsStore, QueryResult, SeriesInfo,
        SeriesQuota, WriteOutcome,
    };
    use serde_json::json;

    use super::{PromStore, matrix, minutes_of, quoted, selector};
    use crate::remote_write::Auth;

    #[test]
    fn a_value_is_quoted_for_promql() {
        assert_eq!(quoted(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(quoted("x\ny"), r#""x\ny""#);
    }

    #[test]
    fn a_selector_names_the_workspace_and_only_safe_matchers() {
        let ws = WorkspaceId::new();
        let matchers = [
            Matcher::eq("resource", "res_\"1"),
            Matcher {
                label: "replica".into(),
                op: MatchOp::Ne,
                value: "0".into(),
            },
            Matcher::eq("bad label", "x"),
        ];
        assert_eq!(
            selector(ws, Some("proc_pids"), "=\"avg\"", &matchers),
            format!(
                r#"{{__name__="proc_pids",one_workspace="{ws}",one_agg="avg",resource="res_\"1"}}"#
            )
        );
    }

    #[test]
    fn each_minute_reads_its_newest_write() {
        let data = json!({ "resultType": "matrix", "result": [
            { "metric": { "__name__": "proc_pids", "one_workspace": "w", "one_agg": "avg", "replica": "0" },
              "values": [[1_700_000_040.0, "1"], [1_700_000_040.001, "2"], [1_700_000_100.0, "5"]] },
            { "metric": { "__name__": "proc_pids", "one_workspace": "w", "one_agg": "count", "replica": "0" },
              "values": [[1_700_000_040.0, "6"], [1_700_000_040.001, "3"], [1_700_000_100.0, "6"]] },
        ]});
        let minutes = minutes_of(Agg::Avg, matrix(&data));
        assert_eq!(minutes.len(), 2);
        assert_eq!(
            minutes[0].labels,
            BTreeMap::from([("replica".to_owned(), "0".to_owned())])
        );
        assert_eq!(minutes[0].at.unix_timestamp(), 1_700_000_040);
        assert!((minutes[0].value.avg - 2.0).abs() < f64::EPSILON);
        assert_eq!(minutes[0].value.count, 3);
        assert!((minutes[1].value.avg - 5.0).abs() < f64::EPSILON);
    }

    /// A [`PromStore`] that makes each write readable before it answers. `VictoriaMetrics` shows a
    /// write a second or two later (its `/internal/force_flush` shows it at once); Prometheus has
    /// no such delay and answers that path 404, which is ignored. The scenarios read straight
    /// after writing, which One's readers never do: they read settled minutes.
    struct Flushed(PromStore, String);

    #[async_trait::async_trait]
    impl MetricsStore for Flushed {
        fn kind(&self) -> &'static str {
            self.0.kind()
        }

        async fn write(
            &self,
            batch: &MetricBatch,
            quota: &dyn SeriesQuota,
        ) -> Result<WriteOutcome, OneError> {
            let outcome = self.0.write(batch, quota).await;
            let _ = reqwest::Client::new()
                .get(format!("{}/internal/force_flush", self.1))
                .send()
                .await;
            outcome
        }

        async fn query(&self, query: &MetricQuery) -> Result<QueryResult, OneError> {
            self.0.query(query).await
        }

        async fn series(
            &self,
            workspace: WorkspaceId,
            name: Option<&str>,
            matchers: &[Matcher],
        ) -> Result<Vec<SeriesInfo>, OneError> {
            self.0.series(workspace, name, matchers).await
        }

        async fn delete_workspace(&self, workspace: WorkspaceId) -> Result<u64, OneError> {
            self.0.delete_workspace(workspace).await
        }
    }

    // The scenarios against a running Prometheus or VictoriaMetrics (both with remote write and the
    // admin API on): `ONE_METRICS_PROM_TEST_URL=http://localhost:9090`.
    ever_one_metrics_api::metrics_store_conformance!(async {
        std::env::var("ONE_METRICS_PROM_TEST_URL").ok().map(|url| {
            let store = Flushed(
                PromStore::new(reqwest::Client::new(), &url, Auth::None),
                url.trim_end_matches('/').to_owned(),
            );
            (store, ())
        })
    });
}
