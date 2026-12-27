//! `kubernetes.drift` (spec 028 / H07 decision 23): every 5 minutes each active cluster's
//! resources are applied again where another manager changed a field Ever One wrote, unless the
//! object or its namespace carries `one.ever.co/paused=true`. Each repaired resource is one
//! `kubernetes.drift` event on the workspace's topic. The work is the adapter's
//! ([`crate::adapter::KubernetesTarget::checkup`]); this job finds the clusters and tells.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::{TargetKind, TargetRow};
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use serde_json::{Value, json};

use crate::adapter::{Drift, KubernetesTarget};
use crate::store::{self, Cluster};
use crate::{Deps, connection};

/// The job kind.
pub(crate) const JOB: &str = "kubernetes.drift";

/// The event a repair is told by.
pub(crate) const EVENT: &str = "kubernetes.drift";

/// What the event carries: which resource, on which target, which objects.
pub(crate) const FIELDS: &[&str] = &["target_id", "project", "environment", "resource", "objects"];

/// The schedule (decision 23: the H02 checkup, 5 minutes).
pub(crate) fn schedule() -> Schedule {
    Schedule {
        kind: JOB,
        every: Duration::from_mins(5),
        payload: json!({}),
    }
}

/// The job.
pub(crate) struct Checkup(pub(crate) Deps);

#[async_trait]
impl JobHandler for Checkup {
    fn kind(&self) -> &'static str {
        JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        match sweep(&self.0, payload["target"].as_str()).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// One checkup of every active cluster (or only `only`). A cluster that cannot be reached is
/// skipped (discovery counts its misses).
pub(crate) async fn sweep(deps: &Deps, only: Option<&str>) -> Result<(), OneError> {
    let cell = OnceLock::new();
    let _ = cell.set(deps.clone());
    let adapter = KubernetesTarget::new(Arc::new(connection::Attached(Arc::new(cell))));
    for cluster in store::active(&deps.pool).await? {
        if only.is_some_and(|t| t != cluster.target_id) {
            continue;
        }
        let row = TargetRow::new(&cluster.target_id, TargetKind::Kubernetes, &cluster.name);
        match adapter.checkup(&row).await {
            Ok(drift) => tell(deps, &cluster, &drift).await?,
            Err(e) => {
                tracing::warn!(target = %cluster.target_id, error = %e, "kubernetes: a drift checkup failed");
            }
        }
    }
    Ok(())
}

/// One `kubernetes.drift` event per repaired resource.
async fn tell(deps: &Deps, cluster: &Cluster, drift: &Drift) -> Result<(), OneError> {
    let Some(ws) = &cluster.workspace_id else {
        return Ok(());
    };
    if drift.restored.is_empty() {
        return Ok(());
    }
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    for (subject, objects) in &drift.restored {
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                store::topic(ws),
                EVENT,
                json!({
                    "target_id": cluster.target_id,
                    "project": subject.project,
                    "environment": subject.environment,
                    "resource": subject.resource,
                    "objects": objects,
                }),
            ),
        )
        .await
        .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(store::pg)
}
