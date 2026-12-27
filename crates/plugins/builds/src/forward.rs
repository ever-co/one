//! A build's kept lines go to the `logs` plugin off the build's step (decision 22): one task per
//! build takes the batches in order (the head as it arrives, the tail and the marker at the end)
//! and writes them in the sink's batch size. A step never holds its transaction while the logs
//! plugin stores tens of thousands of lines; an open transaction holds back every database's
//! clean-up and outbox horizon on the server.
//!
//! Best effort, as before: the build's own log (`p_builds.log_lines`) is the record. Lines of a
//! build whose process stops before they are written are not forwarded.

use ever_one_core::WorkspaceId;
use tokio::sync::mpsc::{Sender, channel};

use crate::Deps;
use crate::logs::{self, Kept};
use crate::store;

/// The sender of each build's forwarding task in this process.
pub(crate) type Forwarders =
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Sender<Vec<Kept>>>>>;

/// Batches a build's task holds before a sender waits: a build sends one per page that still
/// carries head lines and one at its end, so this is backpressure that never shows in practice.
const QUEUED_BATCHES: usize = 16;

/// Queues `kept` for the `logs` plugin; `last` ends the build's task once it wrote everything.
pub(crate) async fn send(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
    build: &str,
    kept: Vec<Kept>,
    last: bool,
) {
    let sender = {
        let mut senders = deps
            .forwarders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sender = (!kept.is_empty()).then(|| {
            senders
                .entry(build.to_owned())
                .or_insert_with(|| {
                    spawn(
                        deps.clone(),
                        workspace,
                        resource.to_owned(),
                        build.to_owned(),
                    )
                })
                .clone()
        });
        if last {
            // The task drains what it was sent, then ends.
            senders.remove(build);
        }
        sender
    };
    if let Some(sender) = sender {
        // A task that ended (its build's target is gone) drops what it is sent.
        let _ = sender.send(kept).await;
    }
}

fn spawn(deps: Deps, workspace: WorkspaceId, resource: String, build: String) -> Sender<Vec<Kept>> {
    let (sender, mut batches) = channel::<Vec<Kept>>(QUEUED_BATCHES);
    tokio::spawn(async move {
        let Some((project, target)) = target(&deps, &resource, &build).await else {
            return;
        };
        while let Some(kept) = batches.recv().await {
            // The sink takes at most `logs::SINK_BATCH` records per call.
            for chunk in kept.chunks(logs::SINK_BATCH) {
                if let Err(e) = deps
                    .logs
                    .write(workspace, &project, logs::entries(&target, chunk))
                    .await
                {
                    tracing::warn!(%build, error = %e,
                        "builds: the logs plugin did not take the build's lines");
                    break;
                }
            }
        }
    });
    sender
}

/// Where a build's records go: its project and the records' target.
async fn target(
    deps: &Deps,
    resource: &str,
    build: &str,
) -> Option<(ever_one_project_registry_api::ProjectRef, logs::Target)> {
    let resource = deps.specs.get(resource).await.ok().flatten()?;
    let project = deps.projects.by_id(&resource.project_id).await.ok()?;
    let deployment = {
        let mut conn = deps.pool.acquire().await.ok()?;
        store::deployment_of(&mut conn, build).await.ok().flatten()
    };
    Some((
        project,
        logs::Target {
            environment: resource.environment.clone(),
            deployment,
            build: build.to_owned(),
        },
    ))
}
