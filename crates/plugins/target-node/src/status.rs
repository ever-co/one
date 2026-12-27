//! The status push (spec 026 / H05 decision 12a): a node sends `workloads.observed`
//! the moment what runs for a workload changes, and a snapshot of every workload every five
//! minutes; this sink turns each into the resource's phase and `Ready` condition with the shared
//! aggregate ([`status_of`]) and reports it. The resources plugin writes only what changed and
//! announces it through the outbox, so a snapshot that changes nothing writes nothing.
//!
//! **A node reports only its own workloads.** The resource must be placed on a node target whose
//! server is the one that sent the event, and the event's environment must be the resource's;
//! anything else is dropped (a node cannot set another server's, or another workspace's,
//! status).

use std::sync::Arc;

use ever_one_deploy_api::workload_target::{Subject, TargetDirectory, TargetKind};
use ever_one_node_proto::frame::Event;
use ever_one_node_proto::runtime::{WORKLOADS_OBSERVED, WorkloadsObserved};
use ever_one_resources_api::aggregate::status_of;
use ever_one_resources_api::model::Condition;
use ever_one_resources_api::slots::{Releases, ResourceSpecs, StatusReport};

use crate::adapter::observed;

/// Turns a node's workload observations into resource status reports.
#[derive(Clone)]
pub struct StatusSink {
    directory: TargetDirectory,
    specs: ResourceSpecs,
    releases: Releases,
}

impl std::fmt::Debug for StatusSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusSink").finish_non_exhaustive()
    }
}

/// Why an observation was not reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skipped {
    /// Not a workload's scope this sink reports (a per-ref instance, or malformed).
    NotReported,
    /// No such resource, or it is being deleted.
    Gone,
    /// The resource is not placed on this server's node target.
    NotThisServer,
}

impl StatusSink {
    /// The sink over the platform's slots.
    #[must_use]
    pub const fn new(directory: TargetDirectory, specs: ResourceSpecs, releases: Releases) -> Self {
        Self {
            directory,
            specs,
            releases,
        }
    }

    /// Reports one observation `server`'s agent sent.
    ///
    /// # Errors
    /// The slots' storage failures; `Ok(Some(skipped))` when nothing was reported.
    pub async fn report(
        &self,
        server: &str,
        change: &WorkloadsObserved,
    ) -> Result<Option<Skipped>, ever_one_core::OneError> {
        let Some((environment, resource)) = change.scope.split_once('/') else {
            return Ok(Some(Skipped::NotReported));
        };
        // A per-ref instance (`res_x@ref`) has its own row and lifecycle (spec H12).
        if resource.contains('@') {
            return Ok(Some(Skipped::NotReported));
        }
        let Some(snapshot) = self.specs.get(resource).await? else {
            return Ok(Some(Skipped::Gone));
        };
        if snapshot.deleted || snapshot.environment_id != environment {
            return Ok(Some(Skipped::Gone));
        }
        let Some(placement) = &snapshot.placement else {
            return Ok(Some(Skipped::NotThisServer));
        };
        let Some(target) = self.directory.resolve(&placement.target).await? else {
            return Ok(Some(Skipped::NotThisServer));
        };
        let on_this_server = target.kind == TargetKind::Node
            && target
                .config
                .get("server_id")
                .and_then(serde_json::Value::as_str)
                == Some(server);
        if !on_this_server {
            return Ok(Some(Skipped::NotThisServer));
        }
        let subject = Subject::new(
            snapshot.workspace,
            snapshot.project_id.clone(),
            snapshot.environment_id.clone(),
            snapshot.id.clone(),
        );
        let (phase, ready) = status_of(&observed(&subject, &change.observed));
        self.releases
            .report_status(StatusReport {
                resource_id: snapshot.id.clone(),
                phase,
                observed_generation: None,
                release_id: None,
                condition: Some(Condition {
                    since: None,
                    ..ready
                }),
            })
            .await?;
        Ok(None)
    }
}

impl ever_one_node_proto::NodeSink for StatusSink {
    fn event(&self, server: &str, event: &Event) {
        if event.kind != WORKLOADS_OBSERVED {
            return;
        }
        let Ok(change) = serde_json::from_value::<WorkloadsObserved>(event.data.clone()) else {
            tracing::warn!(%server, "target-node: a workload observation that does not read");
            return;
        };
        let (sink, server) = (self.clone(), server.to_owned());
        tokio::spawn(async move {
            match sink.report(&server, &change).await {
                Ok(Some(Skipped::NotThisServer)) => {
                    tracing::warn!(%server, scope = %change.scope, "target-node: a node reported a workload that is not placed on it");
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(%server, scope = %change.scope, error = %e, "target-node: the status could not be reported");
                }
            }
        });
    }
}

/// The sink as the node sinks registry takes it.
#[must_use]
pub fn sink(
    directory: TargetDirectory,
    specs: ResourceSpecs,
    releases: Releases,
) -> Arc<StatusSink> {
    Arc::new(StatusSink::new(directory, specs, releases))
}

/// Adds the sink to the node sinks registry when the slots it needs are there: a node's workload
/// observations become resource status.
pub(crate) fn register(r: &ever_one_plugin_api::Resources, directory: TargetDirectory) {
    if let (Some(sinks), Some(specs), Some(releases)) = (
        r.get::<ever_one_node_proto::NodeSinks>(),
        r.get::<ResourceSpecs>(),
        r.get::<Releases>(),
    ) {
        sinks.add(sink(directory, specs, releases));
    }
}

/// The resource `resource` when it is placed on `server`'s node target and not deleted.
///
/// # Errors
/// The slots' storage failures.
pub(crate) async fn placed_on(
    specs: &ResourceSpecs,
    directory: &TargetDirectory,
    server: &str,
    resource: &str,
) -> Result<Option<ever_one_resources_api::slots::ResourceSnapshot>, ever_one_core::OneError> {
    let Some(snapshot) = specs.get(resource).await? else {
        return Ok(None);
    };
    if snapshot.deleted {
        return Ok(None);
    }
    let Some(placement) = &snapshot.placement else {
        return Ok(None);
    };
    let Some(target) = directory.resolve(&placement.target).await? else {
        return Ok(None);
    };
    let here = target.kind == TargetKind::Node
        && target
            .config
            .get("server_id")
            .and_then(serde_json::Value::as_str)
            == Some(server);
    Ok(here.then_some(snapshot))
}
