//! `metrics-fake`: the fake provider of the metrics contract (spec 037 / H16 decision 17). It holds
//! [`FakeStore`], an in-memory [`MetricsStore`] that answers with the contract's reference meaning
//! ([`ever_one_metrics_api::query::evaluate`]), and [`FakePusher`], a metric export that records
//! what it was given. When enabled (`{"enabled": true}` or `ONE_METRICS_FAKE=1`), the plugin
//! installs the store in the `MetricsStores` slot and the pusher in `MetricPushers`. It is off by
//! default, so a production build never keeps metrics in memory.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_metrics_api::query::{StoredMinute, evaluate};
use ever_one_metrics_api::{
    Aggregate, Matcher, MetricBatch, MetricPusher, MetricPushers, MetricQuery, MetricsStore,
    MetricsStores, PushTarget, QueryResult, SeriesInfo, SeriesQuota, TopCount, TopKind, TopQuery,
    TopRow, WriteOutcome, catalogue,
};
use ever_one_plugin_api::PluginId;
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("metrics-fake"),
    name: "Fake metrics store (tests)",
    version: "0.1.0",
    description: "An in-memory metrics store and metric export for tests and offline development.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_METRICS_FAKE"],
    storage: &[],
};

type Key = (WorkspaceId, String, BTreeMap<String, String>);

/// A top count's place: whose host, what kind, which hour, which key.
type TopKey = (WorkspaceId, String, TopKind, OffsetDateTime, String);

/// An in-memory store with the contract's meaning; it keeps top lists by the hour, as `pg` does.
#[derive(Debug, Default)]
pub struct FakeStore {
    series: Mutex<BTreeMap<Key, BTreeMap<OffsetDateTime, Aggregate>>>,
    tops: Mutex<BTreeMap<TopKey, u64>>,
}

/// The start of `at`'s hour.
fn hour_of(at: OffsetDateTime) -> OffsetDateTime {
    let seconds = at.unix_timestamp();
    OffsetDateTime::from_unix_timestamp(seconds - seconds.rem_euclid(3_600)).unwrap_or(at)
}

impl FakeStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl MetricsStore for FakeStore {
    fn kind(&self) -> &'static str {
        "fake"
    }

    async fn write(
        &self,
        batch: &MetricBatch,
        quota: &dyn SeriesQuota,
    ) -> Result<WriteOutcome, OneError> {
        let mut series = self.series.lock().unwrap_or_else(PoisonError::into_inner);
        let mut outcome = WriteOutcome::default();
        for sample in &batch.samples {
            if catalogue::check(&sample.name, &sample.labels).is_err() || !sample.value.is_sound() {
                outcome.refused += 1;
                continue;
            }
            let key = (sample.workspace, sample.name.clone(), sample.labels.clone());
            if !series.contains_key(&key) {
                let held = series
                    .keys()
                    .filter(|(ws, _, _)| *ws == sample.workspace)
                    .count();
                if quota
                    .max_series(sample.workspace)
                    .is_some_and(|max| u64::try_from(held).unwrap_or(u64::MAX) >= max)
                {
                    outcome.over_quota += 1;
                    continue;
                }
            }
            series
                .entry(key)
                .or_default()
                .insert(batch.at, sample.value);
            outcome.accepted += 1;
        }
        Ok(outcome)
    }

    async fn query(&self, query: &MetricQuery) -> Result<QueryResult, OneError> {
        query.validate()?;
        let series = self.series.lock().unwrap_or_else(PoisonError::into_inner);
        let minutes: Vec<StoredMinute> = series
            .iter()
            .filter(|((ws, name, _), _)| *ws == query.workspace && *name == query.series)
            .flat_map(|((_, _, labels), minutes)| {
                minutes.iter().map(|(at, value)| StoredMinute {
                    labels: labels.clone(),
                    at: *at,
                    value: *value,
                })
            })
            .collect();
        Ok(evaluate(query, &minutes))
    }

    async fn series(
        &self,
        workspace: WorkspaceId,
        name: Option<&str>,
        matchers: &[Matcher],
    ) -> Result<Vec<SeriesInfo>, OneError> {
        let series = self.series.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(series
            .iter()
            .filter(|((ws, n, labels), _)| {
                *ws == workspace
                    && name.is_none_or(|name| name == n)
                    && matchers.iter().all(|m| m.matches(labels))
            })
            .filter_map(|((_, n, labels), minutes)| {
                minutes.keys().next_back().map(|last| SeriesInfo {
                    name: n.clone(),
                    labels: labels.clone(),
                    last_seen: *last,
                })
            })
            .collect())
    }

    async fn delete_workspace(&self, workspace: WorkspaceId) -> Result<u64, OneError> {
        let mut series = self.series.lock().unwrap_or_else(PoisonError::into_inner);
        let before = series.len();
        series.retain(|(ws, _, _), _| *ws != workspace);
        self.tops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(ws, ..), _| *ws != workspace);
        Ok(u64::try_from(before - series.len()).unwrap_or(u64::MAX))
    }

    async fn write_top(
        &self,
        minute: OffsetDateTime,
        counts: &[TopCount],
    ) -> Result<u64, OneError> {
        let hour = hour_of(minute);
        let mut tops = self.tops.lock().unwrap_or_else(PoisonError::into_inner);
        let mut kept = 0;
        for c in counts {
            let key = ever_one_metrics_api::traffic::cut_key(&c.key).to_owned();
            *tops
                .entry((c.workspace, c.host.clone(), c.kind, hour, key))
                .or_default() += c.count;
            kept += 1;
        }
        Ok(kept)
    }

    async fn top(&self, query: &TopQuery) -> Result<Vec<TopRow>, OneError> {
        let from = hour_of(query.from);
        let tops = self.tops.lock().unwrap_or_else(PoisonError::into_inner);
        let mut sums: BTreeMap<&str, u64> = BTreeMap::new();
        for ((ws, host, kind, hour, key), n) in tops.iter() {
            if *ws == query.workspace
                && *host == query.host
                && *kind == query.kind
                && *hour >= from
                && *hour < query.to
            {
                *sums.entry(key.as_str()).or_default() += n;
            }
        }
        let rows = sums
            .into_iter()
            .map(|(key, count)| TopRow {
                key: key.to_owned(),
                count,
            })
            .collect();
        Ok(ever_one_metrics_api::traffic::ranked(rows, query.limit))
    }
}

/// A metric export that records what it was given; `{"fail": true}` makes it refuse.
#[derive(Debug, Default)]
pub struct FakePusher {
    pushed: Mutex<Vec<(String, MetricBatch)>>,
}

impl FakePusher {
    /// A pusher that has pushed nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// What it pushed, by export id, oldest first.
    #[must_use]
    pub fn pushed(&self) -> Vec<(String, MetricBatch)> {
        self.pushed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn refuses(target: &PushTarget) -> bool {
    target.config.get("fail").and_then(Value::as_bool) == Some(true)
}

#[async_trait]
impl MetricPusher for FakePusher {
    fn kind(&self) -> &'static str {
        ever_one_metrics_api::kinds::FAKE
    }

    fn config_schema(&self) -> Value {
        json!({ "type": "object", "additionalProperties": false,
                "properties": { "fail": { "type": "boolean", "description": "Refuse every push" } } })
    }

    fn validate(&self, config: &Value) -> Result<(), String> {
        match config.as_object() {
            Some(map) if map.keys().all(|k| k == "fail") => Ok(()),
            Some(_) => Err("the fake export takes only `fail`".into()),
            None => Err("a configuration is an object".into()),
        }
    }

    async fn push(&self, target: &PushTarget, batch: &MetricBatch) -> Result<(), OneError> {
        if refuses(target) {
            return Err(OneError::Upstream {
                service: "metrics-fake".into(),
                message: "the fake export refuses (fail: true)".into(),
            });
        }
        self.pushed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((target.id.clone(), batch.clone()));
        Ok(())
    }

    async fn test(&self, target: &PushTarget) -> Result<(), OneError> {
        if refuses(target) {
            return Err(OneError::Upstream {
                service: "metrics-fake".into(),
                message: "the fake export refuses (fail: true)".into(),
            });
        }
        Ok(())
    }
}

/// The plugin: installs [`FakeStore`] and [`FakePusher`] when enabled.
#[derive(Debug, Default)]
pub struct FakeMetricsPlugin;

impl FakeMetricsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for FakeMetricsPlugin {
    fn manifest(&self) -> &'static ever_one_plugin_api::PluginManifest {
        &MANIFEST
    }

    fn register(
        &self,
        _registrar: &mut ever_one_plugin_api::Registrar<'_>,
    ) -> ever_one_plugin_api::PluginResult<Vec<ever_one_plugin_api::Registration>> {
        Ok(Vec::new())
    }

    async fn init(
        &self,
        cx: &ever_one_plugin_api::PluginContext,
    ) -> ever_one_plugin_api::PluginResult<()> {
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_METRICS_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            return Ok(());
        }
        if let Some(stores) = cx.resources().get::<MetricsStores>() {
            stores
                .install(Arc::new(FakeStore::new()))
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
        }
        if let Some(pushers) = cx.resources().get::<MetricPushers>() {
            pushers
                .register(Arc::new(FakePusher::new()))
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::WorkspaceId;
    use ever_one_metrics_api::conformance::minutes_ago;
    use ever_one_metrics_api::{Aggregate, MetricBatch, MetricPusher, MetricSample, PushTarget};
    use serde_json::json;

    use super::{FakePusher, FakeStore};

    ever_one_metrics_api::metrics_store_conformance!(async { Some((FakeStore::new(), ())) });

    /// Top counts add up per hour, per host and kind, of their workspace only.
    #[tokio::test]
    async fn top_counts_add_up_by_the_hour() {
        use ever_one_metrics_api::{MetricsStore as _, TopCount, TopKind, TopQuery};
        use time::macros::datetime;

        let store = FakeStore::new();
        let (mine, theirs) = (WorkspaceId::new(), WorkspaceId::new());
        let count = |workspace, kind, key: &str, count| TopCount {
            workspace,
            host: "a.test".into(),
            kind,
            key: key.into(),
            count,
        };
        for minute in [
            datetime!(2026-11-29 10:01 UTC),
            datetime!(2026-11-29 10:59 UTC),
        ] {
            store
                .write_top(
                    minute,
                    &[
                        count(mine, TopKind::Path, "/a", 5),
                        count(mine, TopKind::Path, "/b", 7),
                        count(mine, TopKind::Referrer, "x.example", 1),
                        count(theirs, TopKind::Path, "/a", 100),
                    ],
                )
                .await
                .unwrap();
        }
        store
            .write_top(
                datetime!(2026-11-29 12:00 UTC),
                &[count(mine, TopKind::Path, "/c", 50)],
            )
            .await
            .unwrap();
        let query = TopQuery {
            workspace: mine,
            host: "a.test".into(),
            kind: TopKind::Path,
            from: datetime!(2026-11-29 10:30 UTC),
            to: datetime!(2026-11-29 12:00 UTC),
            limit: 10,
        };
        let rows = store.top(&query).await.unwrap();
        let rows: Vec<(&str, u64)> = rows.iter().map(|r| (r.key.as_str(), r.count)).collect();
        assert_eq!(
            rows,
            vec![("/b", 14), ("/a", 10)],
            "the hour `from` falls in counts; `to` is out"
        );
        let wide = TopQuery {
            to: datetime!(2026-11-29 13:00 UTC),
            limit: 1,
            ..query
        };
        assert_eq!(store.top(&wide).await.unwrap()[0].key, "/c");
        store.delete_workspace(mine).await.unwrap();
        assert_eq!(
            store.top(&wide).await.unwrap(),
            Vec::<ever_one_metrics_api::TopRow>::new()
        );
    }

    #[tokio::test]
    async fn the_fake_export_records_and_refuses_on_demand() {
        let pusher = FakePusher::new();
        let batch = MetricBatch {
            node: None,
            at: minutes_ago(1),
            samples: vec![MetricSample {
                workspace: WorkspaceId::new(),
                name: "proc_pids".into(),
                labels: BTreeMap::new(),
                value: Aggregate::one(3.0),
            }],
        };
        let ok = PushTarget {
            id: "mex_1".into(),
            config: json!({}),
            secret: None,
        };
        pusher.push(&ok, &batch).await.unwrap();
        assert_eq!(pusher.pushed().len(), 1);
        assert_eq!(pusher.pushed()[0].0, "mex_1");
        let failing = PushTarget {
            config: json!({ "fail": true }),
            ..ok
        };
        assert!(pusher.push(&failing, &batch).await.is_err());
        assert!(pusher.test(&failing).await.is_err());
        assert_eq!(pusher.pushed().len(), 1, "a refused push is not recorded");
        assert!(pusher.validate(&json!({ "url": "x" })).is_err());
        assert!(pusher.validate(&json!({ "fail": false })).is_ok());
    }
}
