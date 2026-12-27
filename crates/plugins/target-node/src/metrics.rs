//! The node's metrics (spec 037 / H16 decision 12): a node's agent ships one
//! aggregate per series per minute (`Sample.minute`), labelled with the workload. This sink files
//! them in the installation's metrics store ([`MetricsStores`]):
//!
//! - A container's series (`proc_*`) only under a resource placed on the sending server's node
//!   target and in the line's environment, as the status push and the logs sink check, in the
//!   resource's workspace, labelled `project`, `environment`, `resource`, `process`, `replica`,
//!   `release` (a `rel_…` id), `node` and `target`.
//! - The host's series (`node_*`) under the workspace that owns the server's node target; a
//!   platform node's (no workspace) are not kept yet.
//! - Single readings (no `minute`) are left out: a live chart asks the node (`metrics.ring`).
//! - An app's own series (`app_*`, decision 16) are filed as a container's.
//! - A sample's own `workspace`, `project`, `environment`, `resource`, `node` or `target` label
//!   is never taken over the sink's.
//! - The edge's traffic (decision 21): its `edge_*` series are filed as a container's (the
//!   route's workload), and its top counts ([`TrafficCount`]) go to the store's top lists under
//!   the same placement check, in the workload's workspace.

use std::collections::BTreeMap;
use std::sync::Arc;

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_metrics_api::{
    Aggregate, MetricBatch, MetricSample, MetricsStores, SeriesQuota, TopCount, TopKind, Unlimited,
    WriteOutcome,
};
use ever_one_node_proto::frame::{MetricBatch as NodeBatch, Sample, TrafficCount};
use ever_one_resources_api::slots::ResourceSpecs;
use time::OffsetDateTime;

/// Files a node's minute aggregates.
#[derive(Clone)]
pub struct MetricsSink {
    directory: TargetDirectory,
    specs: ResourceSpecs,
    stores: MetricsStores,
    quota: Arc<dyn SeriesQuota>,
}

impl std::fmt::Debug for MetricsSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsSink").finish_non_exhaustive()
    }
}

/// Where a container's series are filed: its workspace and its labels.
type Placed = Option<(WorkspaceId, BTreeMap<String, String>)>;

impl MetricsSink {
    /// The sink over the platform's slots; no series quota until plans set one (H24).
    #[must_use]
    pub fn new(directory: TargetDirectory, specs: ResourceSpecs, stores: MetricsStores) -> Self {
        Self {
            directory,
            specs,
            stores,
            quota: Arc::new(Unlimited),
        }
    }

    /// The workspace and labels a container's samples of `scope` are filed under, if any.
    async fn placed(&self, server: &str, scope: &str) -> Result<Placed, ever_one_core::OneError> {
        let Some((environment, resource)) = scope.split_once('/') else {
            return Ok(None);
        };
        if resource.contains('@') {
            return Ok(None);
        }
        let Some(snapshot) =
            crate::status::placed_on(&self.specs, &self.directory, server, resource).await?
        else {
            return Ok(None);
        };
        if snapshot.environment_id != environment {
            return Ok(None);
        }
        let mut labels = BTreeMap::from([
            ("project".to_owned(), snapshot.project_id.clone()),
            ("environment".to_owned(), snapshot.environment_id.clone()),
            ("resource".to_owned(), snapshot.id.clone()),
            ("node".to_owned(), server.to_owned()),
        ]);
        if let Some(placement) = &snapshot.placement {
            labels.insert("target".to_owned(), placement.target.clone());
        }
        Ok(Some((snapshot.workspace, labels)))
    }

    /// Files `server`'s minute aggregates; what the store kept and dropped.
    ///
    /// # Errors
    /// The slots' and the store's failures.
    pub async fn store(
        &self,
        server: &str,
        samples: Vec<Sample>,
    ) -> Result<WriteOutcome, ever_one_core::OneError> {
        let Some(store) = self.stores.get() else {
            return Ok(WriteOutcome::default());
        };
        let host = self.directory.of_server(server).await?.and_then(|t| {
            t.workspace.map(|ws| {
                let labels = BTreeMap::from([
                    ("node".to_owned(), server.to_owned()),
                    ("target".to_owned(), t.id.clone()),
                ]);
                (ws, labels)
            })
        });
        let mut scopes: BTreeMap<String, Placed> = BTreeMap::new();
        let mut minutes: BTreeMap<u64, Vec<MetricSample>> = BTreeMap::new();
        for sample in samples {
            let Some(minute) = sample.minute else {
                continue;
            };
            let filed = match sample.labels.get("scope") {
                Some(scope) => {
                    if !scopes.contains_key(scope) {
                        let placed = self.placed(server, scope).await?;
                        scopes.insert(scope.clone(), placed);
                    }
                    scopes.get(scope).cloned().flatten()
                }
                None => host.clone(),
            };
            let Some((workspace, mut labels)) = filed else {
                continue;
            };
            for (k, v) in &sample.labels {
                match k.as_str() {
                    // Where it ran is the sink's to say, not the node's.
                    "scope" | "workspace" | "project" | "environment" | "resource" | "node"
                    | "target" => {}
                    "release" if !v.starts_with("rel_") => {}
                    _ => {
                        labels.insert(k.clone(), v.clone());
                    }
                }
            }
            minutes.entry(sample.at_ms).or_default().push(MetricSample {
                workspace,
                name: sample.name,
                labels,
                value: Aggregate {
                    avg: sample.value,
                    min: minute.min,
                    max: minute.max,
                    last: minute.last,
                    count: minute.count,
                },
            });
        }
        let mut outcome = WriteOutcome::default();
        for (at_ms, samples) in minutes {
            let at = OffsetDateTime::from_unix_timestamp(i64::try_from(at_ms / 1_000).unwrap_or(0))
                .unwrap_or(OffsetDateTime::UNIX_EPOCH);
            let batch = MetricBatch {
                node: Some(server.to_owned()),
                at,
                samples,
            };
            let written = store.write(&batch, self.quota.as_ref()).await?;
            outcome.accepted += written.accepted;
            outcome.refused += written.refused;
            outcome.over_quota += written.over_quota;
        }
        Ok(outcome)
    }

    /// Files `server`'s top counts from its edge, each under its workload's workspace when the
    /// workload is placed on that server; how many rows the store kept.
    ///
    /// # Errors
    /// The slots' and the store's failures.
    pub async fn store_traffic(
        &self,
        server: &str,
        counts: Vec<TrafficCount>,
    ) -> Result<u64, ever_one_core::OneError> {
        if self.stores.get().is_none() {
            return Ok(0);
        }
        let mut scopes: BTreeMap<String, Placed> = BTreeMap::new();
        let mut minutes: BTreeMap<u64, Vec<TopCount>> = BTreeMap::new();
        for count in counts {
            let Some(kind) = TopKind::parse(&count.kind) else {
                continue;
            };
            if count.host.is_empty() || count.key.is_empty() || count.count == 0 {
                continue;
            }
            if !scopes.contains_key(&count.scope) {
                let placed = self.placed(server, &count.scope).await?;
                scopes.insert(count.scope.clone(), placed);
            }
            let Some((workspace, _)) = scopes.get(&count.scope).cloned().flatten() else {
                continue;
            };
            // A path is counted as a place, whatever the node sent.
            let key = match kind {
                TopKind::Path => ever_one_metrics_api::traffic::normalise_path(&count.key),
                TopKind::Referrer | TopKind::Country => count.key,
            };
            minutes
                .entry(count.at_ms - count.at_ms % 60_000)
                .or_default()
                .push(TopCount {
                    workspace,
                    host: count.host,
                    kind,
                    key,
                    count: count.count,
                });
        }
        let mut kept = 0;
        for (at_ms, counts) in minutes {
            let minute =
                OffsetDateTime::from_unix_timestamp(i64::try_from(at_ms / 1_000).unwrap_or(0))
                    .unwrap_or(OffsetDateTime::UNIX_EPOCH);
            kept += self.stores.write_top(minute, &counts).await?;
        }
        Ok(kept)
    }
}

impl ever_one_node_proto::NodeSink for MetricsSink {
    fn metrics(&self, server: &str, batch: &NodeBatch) {
        let samples: Vec<Sample> = batch
            .samples
            .iter()
            .filter(|s| s.minute.is_some())
            .cloned()
            .collect();
        if !batch.traffic.is_empty() {
            let (sink, server) = (self.clone(), server.to_owned());
            let counts = batch.traffic.clone();
            tokio::spawn(async move {
                if let Err(e) = sink.store_traffic(&server, counts).await {
                    tracing::warn!(%server, error = %e, "target-node: a node's traffic counts could not be kept");
                }
            });
        }
        if samples.is_empty() {
            return;
        }
        let (sink, server) = (self.clone(), server.to_owned());
        tokio::spawn(async move {
            match sink.store(&server, samples).await {
                Ok(outcome) if outcome.refused > 0 || outcome.over_quota > 0 => {
                    tracing::debug!(%server, refused = outcome.refused, over_quota = outcome.over_quota,
                        "target-node: some of a node's samples were not kept");
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(%server, error = %e, "target-node: a node's metrics could not be kept");
                }
            }
        });
    }
}

/// Adds the sink to the node sinks registry when the slots it needs are there.
pub(crate) fn register(r: &ever_one_plugin_api::Resources, directory: TargetDirectory) {
    if let (Some(sinks), Some(specs), Some(stores)) = (
        r.get::<ever_one_node_proto::NodeSinks>(),
        r.get::<ResourceSpecs>(),
        r.get::<MetricsStores>(),
    ) {
        sinks.add(Arc::new(MetricsSink::new(directory, specs, stores)));
    }
}
