//! A metrics store for the plugin's unit tests (the scrape and the dashboards): minutes kept in
//! memory and answered with the metrics contract's reference meaning (`query::evaluate`).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_metrics_api::query::{StoredMinute, evaluate};
use ever_one_metrics_api::{
    Aggregate, Matcher, MetricBatch, MetricQuery, MetricsStore, QueryResult, SeriesInfo,
    SeriesQuota, WriteOutcome,
};
use time::OffsetDateTime;

type Key = (WorkspaceId, String, BTreeMap<String, String>);

/// The tests' own store: the minutes written, answered with the contract's reference meaning.
/// Plugins never depend on each other, so the metrics plugin's fake is not used here.
#[derive(Default)]
pub(crate) struct Minutes(Mutex<BTreeMap<Key, BTreeMap<OffsetDateTime, Aggregate>>>);

#[async_trait]
impl MetricsStore for Minutes {
    fn kind(&self) -> &'static str {
        "test"
    }

    async fn write(
        &self,
        batch: &MetricBatch,
        _quota: &dyn SeriesQuota,
    ) -> Result<WriteOutcome, OneError> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut outcome = WriteOutcome::default();
        for sample in &batch.samples {
            let key = (sample.workspace, sample.name.clone(), sample.labels.clone());
            held.entry(key).or_default().insert(batch.at, sample.value);
            outcome.accepted += 1;
        }
        Ok(outcome)
    }

    async fn query(&self, query: &MetricQuery) -> Result<QueryResult, OneError> {
        query.validate()?;
        let held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let minutes: Vec<StoredMinute> = held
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
        let held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(held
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
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let before = held.len();
        held.retain(|(ws, _, _), _| *ws != workspace);
        Ok(u64::try_from(before - held.len()).unwrap_or(u64::MAX))
    }
}
