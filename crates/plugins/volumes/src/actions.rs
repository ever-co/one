//! The volume actions (spec 034 / H13 §5): each is a route, an assistant tool and an
//! MCP tool through the platform's action layer. An action that changes a target starts a program
//! ([`crate::programs`]) in its own transaction, with its audit row, and answers its id.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::pipeline::DeployRequests;
use ever_one_deploy_api::volume_target::{Consistency, SnapshotReason};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_programs::{StartOptions, Starter};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::placed::Lookup;
use crate::programs::{
    Delete, DeleteState, RESTORE_DEADLINE, Reset, Restore, RestoreState, Take, TakeState,
};
use crate::snapshots::{SnapshotRow, Snapshots, new_id};
use crate::{MANAGE, READ, WRITE};

/// What the actions need.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) starter: Option<Starter>,
    pub(crate) lookup: Lookup,
    pub(crate) snapshots: Snapshots,
    /// H03's deploy requests: a restore stops and starts the volume's consumers through them.
    pub(crate) deploys: DeployRequests,
}

/// Every volume action.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(TakeSnapshot(deps.clone())),
        Arc::new(ListSnapshots(deps.clone())),
        Arc::new(DeleteSnapshot(deps.clone())),
        Arc::new(RestoreSnapshot(deps.clone())),
        Arc::new(ResetVolume(deps.clone())),
        Arc::new(ListOrphans(deps.clone())),
    ]
}

fn required<'a>(input: &'a Value, field: &str) -> Result<&'a str, OneError> {
    input[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OneError::invalid(format!("`{field}` is required")))
}

fn starter(deps: &Deps) -> Result<&Starter, OneError> {
    deps.starter
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("the programs engine is not running".into()))
}

fn pg(e: impl std::fmt::Display) -> OneError {
    OneError::internal(format!("volumes: {e}"))
}

const VOLUME: &str = "The volume resource (`res_…`)";

/// A snapshot as the actions show it: never where the target keeps it.
fn shown(row: &SnapshotRow) -> Value {
    json!({
        "id": row.snapshot.id,
        "volume": row.volume_id,
        "kind": row.snapshot.kind,
        "location": row.snapshot.location,
        "size_bytes": row.snapshot.size_bytes,
        "consistency": row.snapshot.consistency,
        "reason": row.reason,
        "manual": row.manual,
        "state": row.state,
        "key_version": row.snapshot.key_version,
    })
}

/// `volumes.snapshot`: a manual snapshot of a volume (decision 25).
pub(crate) struct TakeSnapshot(Deps);

#[async_trait]
impl Action for TakeSnapshot {
    fn name(&self) -> &'static str {
        "volumes.snapshot"
    }

    fn description(&self) -> &'static str {
        "Take a snapshot of a volume where it lives: a copy by reference of an image volume (its filesystem frozen for the moment it takes), else an archive of its files beside it. A manual snapshot stays until it is deleted; a volume keeps at most ten, so the oldest automatic one goes to make room, and a full set of manual ones refuses another. Answers the snapshot's id and the program that takes it."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "volume": { "type": "string", "minLength": 1, "maxLength": 64, "description": VOLUME },
                "consistency": { "type": "string", "enum": ["crash"],
                    "description": "`crash` (the default): what a power cut would leave. Application-consistent snapshots, with the volume's hooks, come later" }
            },
            "required": ["volume"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        WRITE
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        let starter = starter(deps)?;
        let volume = required(&input, "volume")?;
        if input["consistency"].as_str().is_some_and(|c| c != "crash") {
            return Err(OneError::invalid(
                "only `crash` snapshots are taken for now: application-consistent ones run the volume's hooks, which come later",
            ));
        }
        let placed = deps.lookup.placed(Some(cx.workspace), volume).await?;
        if placed
            .adapter
            .capabilities(&placed.row)
            .snapshots
            .is_empty()
        {
            return Err(OneError::invalid(format!(
                "the target `{}` takes no snapshots of volumes",
                placed.row.name
            )));
        }
        let id = new_id();
        let by = cx.principal.account().map(|a| a.to_string());
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let program = starter
            .start::<Take>(
                &mut tx,
                Some(&placed.resource.id),
                &TakeState {
                    snapshot: id.clone(),
                    workspace: cx.workspace,
                    volume: placed.resource.id.clone(),
                    reason: SnapshotReason::Manual,
                    consistency: Consistency::Crash,
                    by: by.clone(),
                },
                StartOptions {
                    workspace: Some(cx.workspace),
                    created_by: by,
                    on_conflict: None,
                },
            )
            .await?;
        let entry = ever_one_audit::Entry::new(&cx.principal, "volumes.snapshot")
            .target(id.clone())
            .data(json!({ "volume": placed.resource.id }))
            .in_workspace(cx.workspace);
        ever_one_audit::record(&mut tx, &entry)
            .await
            .map_err(OneError::from)?;
        tx.commit().await.map_err(pg)?;
        Ok(json!({ "snapshot": id, "program": program.id.as_str() }))
    }
}

/// `volumes.snapshots.list`: a volume's snapshots, oldest first.
pub(crate) struct ListSnapshots(Deps);

#[async_trait]
impl Action for ListSnapshots {
    fn name(&self) -> &'static str {
        "volumes.snapshots.list"
    }

    fn description(&self) -> &'static str {
        "List a volume's snapshots, oldest first: each one's kind (a copy by reference, an archive, a cluster snapshot), size, why it was taken, whether a person asked for it (kept until deleted) and its state (`creating`, `available`, `deleting`)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "volume": { "type": "string", "minLength": 1, "maxLength": 64, "description": VOLUME }
            },
            "required": ["volume"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        READ
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let volume = required(&input, "volume")?;
        let rows = self.0.snapshots.list(cx.workspace, volume).await?;
        Ok(json!({ "snapshots": rows.iter().map(shown).collect::<Vec<_>>() }))
    }
}

/// `volumes.snapshot_delete`: deletes one snapshot of a volume.
pub(crate) struct DeleteSnapshot(Deps);

#[async_trait]
impl Action for DeleteSnapshot {
    fn name(&self) -> &'static str {
        "volumes.snapshot_delete"
    }

    fn description(&self) -> &'static str {
        "Delete one snapshot of a volume, where its target keeps it. It stops counting against the volume's ten at once; a target that cannot be reached deletes it when it can. Answers the program that deletes it."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "volume": { "type": "string", "minLength": 1, "maxLength": 64, "description": VOLUME },
                "snapshot": { "type": "string", "minLength": 1, "maxLength": 64,
                              "description": "The snapshot (`snap_…`)" }
            },
            "required": ["volume", "snapshot"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        WRITE
    }

    fn destructive(&self) -> bool {
        true
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        let starter = starter(deps)?;
        let volume = required(&input, "volume")?;
        let snapshot = required(&input, "snapshot")?;
        let row = deps
            .snapshots
            .list(cx.workspace, volume)
            .await?
            .into_iter()
            .find(|r| r.snapshot.id == snapshot)
            .ok_or_else(|| OneError::not_found(format!("snapshot {snapshot}")))?;
        if row.state == "creating" {
            return Err(OneError::Conflict(format!(
                "volume-snapshot: `{snapshot}` is still being taken"
            )));
        }
        // The volume must still be where it was: the program deletes through its target.
        let placed = deps.lookup.placed(Some(cx.workspace), volume).await?;
        let by = cx.principal.account().map(|a| a.to_string());
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let program = starter
            .start::<Delete>(
                &mut tx,
                Some(&placed.resource.id),
                &DeleteState {
                    snapshot: snapshot.to_owned(),
                    workspace: cx.workspace,
                    volume: placed.resource.id.clone(),
                },
                StartOptions {
                    workspace: Some(cx.workspace),
                    created_by: by,
                    on_conflict: None,
                },
            )
            .await?;
        let entry = ever_one_audit::Entry::new(&cx.principal, "volumes.snapshot_delete")
            .target(snapshot.to_owned())
            .data(json!({ "volume": placed.resource.id, "manual": row.manual }))
            .in_workspace(cx.workspace);
        ever_one_audit::record(&mut tx, &entry)
            .await
            .map_err(OneError::from)?;
        tx.commit().await.map_err(pg)?;
        Ok(json!({ "snapshot": snapshot, "program": program.id.as_str() }))
    }
}

/// `volumes.restore`: replaces a volume's content with one of its snapshots (decision 26), after
/// an automatic snapshot of what it replaces.
pub(crate) struct RestoreSnapshot(Deps);

#[async_trait]
impl Action for RestoreSnapshot {
    fn name(&self) -> &'static str {
        "volumes.restore"
    }

    fn description(&self) -> &'static str {
        "Restore a volume from one of its snapshots: its content is replaced by the snapshot's. A snapshot of what it replaces is taken first (kept 30 days). Its consumers are stopped first and started again after (if the restore fails while the content is being replaced, they stay stopped). Answers the program that restores it and the snapshot taken before."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "volume": { "type": "string", "minLength": 1, "maxLength": 64, "description": VOLUME },
                "snapshot": { "type": "string", "minLength": 1, "maxLength": 64,
                              "description": "The snapshot to restore (`snap_…`), one of the volume's" }
            },
            "required": ["volume", "snapshot"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        MANAGE
    }

    fn destructive(&self) -> bool {
        true
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        let starter = starter(deps)?;
        let volume = required(&input, "volume")?;
        let snapshot = required(&input, "snapshot")?;
        let row = deps
            .snapshots
            .list(cx.workspace, volume)
            .await?
            .into_iter()
            .find(|r| r.snapshot.id == snapshot)
            .ok_or_else(|| OneError::not_found(format!("snapshot {snapshot}")))?;
        if row.state != "available" {
            return Err(OneError::Conflict(format!(
                "volume-restore: `{snapshot}` is {}, not available",
                if row.state == "creating" {
                    "still being taken"
                } else {
                    "being deleted"
                }
            )));
        }
        let placed = deps.lookup.placed(Some(cx.workspace), volume).await?;
        if !placed.adapter.capabilities(&placed.row).restore {
            return Err(OneError::invalid(format!(
                "the target `{}` does not restore volumes",
                placed.row.name
            )));
        }
        let before = new_id();
        let by = cx.principal.account().map(|a| a.to_string());
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        // No expiry pass deletes the snapshot while the restore may still read it.
        if !Snapshots::hold(&mut tx, snapshot, RESTORE_DEADLINE).await? {
            return Err(OneError::Conflict(format!(
                "volume-restore: `{snapshot}` is being deleted, not available"
            )));
        }
        let program = starter
            .start::<Restore>(
                &mut tx,
                Some(&placed.resource.id),
                &RestoreState {
                    snapshot: snapshot.to_owned(),
                    before: before.clone(),
                    workspace: cx.workspace,
                    volume: placed.resource.id.clone(),
                    by: by.clone(),
                    stopped: Vec::new(),
                    stop_by: None,
                    replacing: false,
                    reset: false,
                },
                StartOptions {
                    workspace: Some(cx.workspace),
                    created_by: by,
                    on_conflict: None,
                },
            )
            .await?;
        let entry = ever_one_audit::Entry::new(&cx.principal, "volumes.restore")
            .target(placed.resource.id.clone())
            .data(json!({ "snapshot": snapshot, "before": before }))
            .in_workspace(cx.workspace);
        ever_one_audit::record(&mut tx, &entry)
            .await
            .map_err(OneError::from)?;
        tx.commit().await.map_err(pg)?;
        Ok(json!({
            "volume": placed.resource.id,
            "snapshot": snapshot,
            "before": before,
            "program": program.id.as_str(),
        }))
    }
}

/// `volumes.reset` (decision 27; the "fresh volume" redeploy option): empties a
/// volume in place once its name is typed again, after an automatic snapshot of what it holds.
pub(crate) struct ResetVolume(Deps);

#[async_trait]
impl Action for ResetVolume {
    fn name(&self) -> &'static str {
        "volumes.reset"
    }

    fn description(&self) -> &'static str {
        "Reset a volume: every file in it is removed, and the volume itself stays (its size, driver and key). Type the volume's name in `confirm`. A snapshot of what it holds is taken first (kept 30 days), so it can be restored. Its consumers are stopped first and started again after (if the reset fails while the volume is being emptied, they stay stopped). Answers the program that resets it and the snapshot taken before."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "volume": { "type": "string", "minLength": 1, "maxLength": 64, "description": VOLUME },
                "confirm": { "type": "string", "minLength": 1, "maxLength": 128,
                             "description": "The volume's name, typed again to confirm that its files go" }
            },
            "required": ["volume", "confirm"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        MANAGE
    }

    fn destructive(&self) -> bool {
        true
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        let starter = starter(deps)?;
        let volume = required(&input, "volume")?;
        let confirm = required(&input, "confirm")?;
        let placed = deps.lookup.placed(Some(cx.workspace), volume).await?;
        if confirm != placed.resource.name {
            return Err(OneError::invalid(format!(
                "volume-reset: `confirm` must be the volume's name, `{}`",
                placed.resource.name
            )));
        }
        if !placed.adapter.capabilities(&placed.row).wipe {
            return Err(OneError::invalid(format!(
                "the target `{}` does not reset volumes",
                placed.row.name
            )));
        }
        let before = new_id();
        let by = cx.principal.account().map(|a| a.to_string());
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let program = starter
            .start::<Reset>(
                &mut tx,
                Some(&placed.resource.id),
                &RestoreState {
                    snapshot: String::new(),
                    before: before.clone(),
                    workspace: cx.workspace,
                    volume: placed.resource.id.clone(),
                    by: by.clone(),
                    stopped: Vec::new(),
                    stop_by: None,
                    replacing: false,
                    reset: true,
                },
                StartOptions {
                    workspace: Some(cx.workspace),
                    created_by: by,
                    on_conflict: None,
                },
            )
            .await?;
        let entry = ever_one_audit::Entry::new(&cx.principal, "volumes.reset")
            .target(placed.resource.id.clone())
            .data(json!({ "before": before }))
            .in_workspace(cx.workspace);
        ever_one_audit::record(&mut tx, &entry)
            .await
            .map_err(OneError::from)?;
        tx.commit().await.map_err(pg)?;
        Ok(json!({
            "volume": placed.resource.id,
            "before": before,
            "program": program.id.as_str(),
        }))
    }
}

/// `volumes.orphans` (plan §4's reconcile): the volumes carrying One's label that a
/// target of the workspace holds and that no volume of the workspace names any more (no live or
/// deleted resource, no row): reported, never deleted.
pub(crate) struct ListOrphans(Deps);

#[async_trait]
impl Action for ListOrphans {
    fn name(&self) -> &'static str {
        "volumes.orphans"
    }

    fn description(&self) -> &'static str {
        "List the volumes on a target that carry One's label but that no volume of this workspace names any more (left behind by a failed destroy, or by a resource removed outside One). Nothing is deleted: each is shown with its name on the target and the resource its label names."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": { "type": "string", "minLength": 1, "maxLength": 64,
                            "description": "The target (`tgt_…`)" }
            },
            "required": ["target"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        READ
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        let target = required(&input, "target")?;
        let (row, adapter) = deps.lookup.target(target).await?;
        if row.workspace != Some(cx.workspace) {
            return Err(OneError::not_found(format!("target {target}")));
        }
        let listed = adapter
            .list(&ever_one_deploy_api::workload_target::TargetCx::new(), &row)
            .await
            .map_err(|e| match e {
                ever_one_deploy_api::workload_target::TargetError::Unsupported(_) => {
                    OneError::invalid(format!("the target `{}` does not list volumes", row.name))
                }
                other => OneError::Conflict(format!("the target `{}`: {other}", row.name)),
            })?;
        let mut orphans = Vec::new();
        for volume in listed {
            // Not a volume resource's (an app's own named volume): not this report's.
            let Some(id) = &volume.resource else {
                continue;
            };
            // A resource, live or a tombstone, still names it (one of another workspace is not
            // this workspace's to report).
            if deps.lookup.specs.get(id).await?.is_some() {
                continue;
            }
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM p_volumes.volumes \
                 WHERE resource_id = $1 AND state <> 'deleted')",
            )
            .bind(id)
            .fetch_one(&deps.pool)
            .await
            .map_err(pg)?;
            if held {
                continue;
            }
            orphans.push(json!({
                "external_name": volume.external_name,
                "resource": volume.resource,
                "size_bytes": volume.size_bytes,
                "encrypted": volume.encrypted,
            }));
        }
        Ok(json!({ "target": row.id, "orphans": orphans }))
    }
}
