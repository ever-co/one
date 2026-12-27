//! `kubernetes.discover` (spec 028 / H07 decision 8, plan §4): every 10 minutes each active
//! cluster is discovered again and reported to the target registry. Three failed passes in a
//! row make the target `unreachable` (its workloads keep running; new applies wait), and the
//! next good pass makes it `healthy` again. A change of health is one event on the topic.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::TargetHealth;
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use serde_json::{Value, json};

use crate::store::{self, Cluster};
use crate::{Deps, attach, connection, discover};

/// The job kind.
pub(crate) const JOB: &str = "kubernetes.discover";

/// Failed passes in a row after which a cluster is unreachable.
pub(crate) const MISSES: i32 = 3;

/// The schedule.
pub(crate) fn schedule() -> Schedule {
    Schedule {
        kind: JOB,
        every: Duration::from_mins(10),
        payload: json!({}),
    }
}

/// The job.
pub(crate) struct Discover(pub(crate) Deps);

#[async_trait]
impl JobHandler for Discover {
    fn kind(&self) -> &'static str {
        JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let only = payload["target"].as_str();
        match sweep(&self.0, only).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// One pass over every active cluster (or only `only`).
pub(crate) async fn sweep(deps: &Deps, only: Option<&str>) -> Result<(), OneError> {
    for cluster in store::active(&deps.pool).await? {
        if only.is_some_and(|t| t != cluster.target_id) {
            continue;
        }
        if let Err(e) = pass(deps, &cluster).await {
            tracing::warn!(target = %cluster.target_id, error = %e, "kubernetes: a discovery pass failed");
        }
    }
    Ok(())
}

/// Discovers one cluster and records the outcome.
pub(crate) async fn pass(deps: &Deps, cluster: &Cluster) -> Result<(), OneError> {
    let found = match connection::for_cluster(deps, cluster) {
        Ok(client) => discover::discover(&client).await.map_err(OneError::from),
        Err(e) => Err(e),
    };
    match found {
        Ok(facts) => {
            attach::report_discovery(deps, cluster, &facts, TargetHealth::Healthy).await?;
            let doc = serde_json::to_value(&facts).map_err(OneError::internal)?;
            let mut tx = deps.pool.begin().await.map_err(store::pg)?;
            store::set_facts(&mut tx, &cluster.target_id, &doc).await?;
            // Back from unreachable: say so once.
            if cluster.misses >= MISSES
                && let Some(row) = store::by_target_in(&mut tx, &cluster.target_id).await?
            {
                store::announce(&mut tx, &row, "healthy").await?;
            }
            tx.commit().await.map_err(store::pg)
        }
        Err(e) => {
            let misses = store::missed(&deps.pool, &cluster.target_id).await?;
            if misses == MISSES {
                let facts = cluster.facts().unwrap_or_default();
                attach::report_discovery(deps, cluster, &facts, TargetHealth::Unreachable).await?;
                let mut tx = deps.pool.begin().await.map_err(store::pg)?;
                if let Some(row) = store::by_target_in(&mut tx, &cluster.target_id).await? {
                    store::announce(&mut tx, &row, "unreachable").await?;
                }
                tx.commit().await.map_err(store::pg)?;
            }
            Err(e)
        }
    }
}
