//! A volume's data destroyed when its resource is purged (spec 034 / H13 decision 33).
//!
//! H01 keeps a deleted `volume` as a tombstone for 7 days, and purges a data-bearing tombstone only
//! with its destroy confirmed (H01 decision 11). The data stays on its target meanwhile. The purge
//! deletes the resource's row, and its event names no target, so [`Watcher`] records where the
//! volume lives when it is deleted (its `p_volumes.volumes` row, `retained`), forgets that when it
//! is restored (`available`), and on the purge starts [`Destroy`] once (the row turns `deleting`).
//!
//! **`volumes.destroy`** runs in the volume's `volume-lifecycle` group and supersedes what runs
//! there: `snapshots` deletes the snapshots kept on the target (one exported to storage stays),
//! `data` deletes the volume's data through its target (`VolumeTarget::delete`, idempotent by the
//! program), and `forget` drops the volume's row, or marks it `deleted` while a snapshot in storage
//! still names it. A target that cannot be reached is waited for; one that is gone ends the program
//! with that said (its data is out of One's reach).

use async_trait::async_trait;
use ever_one_core::{Event, OneError, Principal, WorkspaceId};
use ever_one_deploy_api::volume_target::{SnapshotLocation, VolumeDriver, VolumeRef};
use ever_one_deploy_api::workload_target::{IdempotencyKey, TargetCx};
use ever_one_plugin_api::EventConsumer;
use ever_one_programs::{
    Flow, OnConflict, Program, Spec, StartOptions, Starter, StepCx, StepError, StepResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::placed::Lookup;
use crate::programs::{LIFECYCLE, refused, storage};
use crate::snapshots::Snapshots;

/// What a destroy remembers: the volume as its target holds it, and that target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroyState {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The volume, as the target's verbs take it.
    pub volume: VolumeRef,
    /// The target it lives on (`tgt_…`).
    pub target: String,
}

/// `volumes.destroy` (decision 33).
pub struct Destroy {
    pub(crate) lookup: Lookup,
    pub(crate) snapshots: Snapshots,
}

impl std::fmt::Debug for Destroy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Destroy").finish_non_exhaustive()
    }
}

impl Destroy {
    /// Deletes the snapshots the target keeps (on its node or in its cluster), then forgets them;
    /// one exported to storage stays.
    async fn snapshots(&self, cx: &StepCx<'_>, state: &DestroyState) -> StepResult {
        let (row, adapter) = match self.lookup.target(&state.target).await {
            Ok(found) => found,
            Err(e) => return Err(gone(&e, state)),
        };
        let kept = self
            .snapshots
            .list(state.workspace, &state.volume.id)
            .await
            .map_err(|e| storage(&e))?;
        for snap in kept
            .into_iter()
            .filter(|r| r.snapshot.location != SnapshotLocation::Storage)
        {
            if let Err(e) = adapter
                .delete_snapshot(&TargetCx::new(), &row, &state.volume, &snap.snapshot)
                .await
            {
                return refused(
                    e,
                    &format!("the snapshot `{}` was not deleted", snap.snapshot.id),
                    cx,
                );
            }
            sqlx::query("DELETE FROM p_volumes.snapshots WHERE id = $1")
                .bind(&snap.snapshot.id)
                .execute(&self.lookup.pool)
                .await
                .map_err(|e| StepError::transient(e.to_string()))?;
        }
        Ok(Flow::next("data"))
    }

    /// Deletes the volume's data through its target; a volume already gone is a success.
    async fn data(&self, cx: &StepCx<'_>, state: &DestroyState) -> StepResult {
        let (row, adapter) = match self.lookup.target(&state.target).await {
            Ok(found) => found,
            Err(e) => return Err(gone(&e, state)),
        };
        let key = IdempotencyKey::derived(&format!("volumes.destroy:{}", cx.id()));
        match adapter
            .delete(&TargetCx::new(), &row, &state.volume, key)
            .await
        {
            Ok(()) => Ok(Flow::next("forget")),
            Err(e) => refused(
                e,
                &format!("the data of `{}` was not deleted", state.volume.id),
                cx,
            ),
        }
    }

    /// Drops the volume's row, or marks it `deleted` while a snapshot in storage names it.
    async fn forget(&self, state: &DestroyState) -> StepResult {
        let mut tx = self
            .lookup
            .pool
            .begin()
            .await
            .map_err(|e| StepError::transient(e.to_string()))?;
        let stored: i64 =
            sqlx::query_scalar("SELECT count(*) FROM p_volumes.snapshots WHERE volume_id = $1")
                .bind(&state.volume.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| StepError::transient(e.to_string()))?;
        if stored == 0 {
            sqlx::query("DELETE FROM p_volumes.volumes WHERE resource_id = $1")
                .bind(&state.volume.id)
                .execute(&mut *tx)
                .await
                .map_err(|e| StepError::transient(e.to_string()))?;
        } else {
            sqlx::query(
                "UPDATE p_volumes.volumes SET state = 'deleted', updated_at = now() \
                 WHERE resource_id = $1",
            )
            .bind(&state.volume.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| StepError::transient(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| StepError::transient(e.to_string()))?;
        Flow::done(&json!({
            "volume": state.volume.id,
            "target": state.target,
            "deleted": true,
            "snapshots_kept": stored,
        }))
    }
}

/// The target is gone, or holds no volumes here any more: the data is out of reach.
fn gone(e: &OneError, state: &DestroyState) -> StepError {
    if e.is_retryable() {
        return StepError::transient(e.to_string());
    }
    StepError::permanent(format!(
        "`{}` was not destroyed: {e} (its data stays where the target keeps it)",
        state.volume.id
    ))
}

#[async_trait]
impl Program for Destroy {
    const KIND: &'static str = "volumes.destroy";
    type State = DestroyState;

    fn spec(&self) -> Spec {
        Spec {
            start: "snapshots",
            group: Some(LIFECYCLE),
            on_conflict: OnConflict::Supersede,
            // Removing a large volume's files (a `dir` volume's tree) can take a while.
            label_budgets: &[
                ("snapshots", ever_one_programs::MAX_STEP_BUDGET),
                ("data", ever_one_programs::MAX_STEP_BUDGET),
            ],
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut DestroyState) -> StepResult {
        match cx.label() {
            "snapshots" => self.snapshots(cx, state).await,
            "data" => self.data(cx, state).await,
            "forget" => self.forget(state).await,
            other => Err(StepError::permanent(format!(
                "volumes.destroy has no step `{other}`"
            ))),
        }
    }
}

/// A retained volume's row as the purge reads it: its target, external name, driver, node, size,
/// encryption and key version.
type Kept = (
    String,
    Option<String>,
    String,
    Option<String>,
    i32,
    bool,
    i32,
);

/// `volumes.destroy`'s trigger: the volume resource's deletion, restoration and purge.
pub(crate) struct Watcher {
    pub(crate) lookup: Lookup,
    pub(crate) starter: Option<Starter>,
}

impl Watcher {
    /// A deleted volume: where it lives, kept for its purge (`retained`). One never placed, or
    /// whose target is gone, holds no data One can reach: nothing to keep.
    /// A volume made, changed or moved: its row says where it lives now, so the
    /// usage pass finds it. One not placed has no row yet.
    async fn track(&self, workspace: WorkspaceId, id: &str) -> Result<(), OneError> {
        let placed = match self.lookup.placed(Some(workspace), id).await {
            Ok(placed) => placed,
            Err(OneError::NotFound(_) | OneError::Invalid(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let v = &placed.volume;
        sqlx::query(
            "INSERT INTO p_volumes.volumes \
                 (resource_id, workspace_id, target_id, node_target_id, driver, size_gib, \
                  encrypted, key_version, external_name) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT (resource_id) DO UPDATE \
                 SET target_id = EXCLUDED.target_id, node_target_id = EXCLUDED.node_target_id, \
                     size_gib = EXCLUDED.size_gib, updated_at = now() \
             WHERE p_volumes.volumes.workspace_id = EXCLUDED.workspace_id \
               AND p_volumes.volumes.state NOT IN ('retained', 'deleting', 'deleted')",
        )
        .bind(&v.id)
        .bind(workspace.to_string())
        .bind(&placed.row.id)
        .bind(&v.node)
        .bind(v.driver.as_str())
        .bind(i32::try_from(v.size_gib.clamp(1, 16_384)).unwrap_or(1))
        .bind(v.encrypted)
        .bind(i32::try_from(v.key_version).unwrap_or(0))
        .bind(&v.external_name)
        .execute(&self.lookup.pool)
        .await
        .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
        Ok(())
    }

    async fn retain(&self, workspace: WorkspaceId, id: &str) -> Result<(), OneError> {
        let placed = match self.lookup.tombstoned(workspace, id).await {
            Ok(placed) => placed,
            Err(OneError::NotFound(_) | OneError::Invalid(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let v = &placed.volume;
        sqlx::query(
            "INSERT INTO p_volumes.volumes \
                 (resource_id, workspace_id, target_id, node_target_id, driver, size_gib, \
                  encrypted, key_version, external_name, state) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'retained') \
             ON CONFLICT (resource_id) DO UPDATE \
                 SET target_id = EXCLUDED.target_id, node_target_id = EXCLUDED.node_target_id, \
                     external_name = EXCLUDED.external_name, state = 'retained', \
                     updated_at = now() \
             WHERE p_volumes.volumes.workspace_id = EXCLUDED.workspace_id \
               AND p_volumes.volumes.state NOT IN ('deleting', 'deleted')",
        )
        .bind(&v.id)
        .bind(workspace.to_string())
        .bind(&placed.row.id)
        .bind(&v.node)
        .bind(v.driver.as_str())
        .bind(i32::try_from(v.size_gib.clamp(1, 16_384)).unwrap_or(1))
        .bind(v.encrypted)
        .bind(i32::try_from(v.key_version).unwrap_or(0))
        .bind(&v.external_name)
        .execute(&self.lookup.pool)
        .await
        .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
        Ok(())
    }

    /// A restored volume is in use again.
    async fn restored(&self, workspace: WorkspaceId, id: &str) -> Result<(), OneError> {
        sqlx::query(
            "UPDATE p_volumes.volumes SET state = 'available', updated_at = now() \
             WHERE resource_id = $1 AND workspace_id = $2 AND state = 'retained'",
        )
        .bind(id)
        .bind(workspace.to_string())
        .execute(&self.lookup.pool)
        .await
        .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
        Ok(())
    }

    /// A purged volume: its destroy starts, once (the row turns `deleting` in the same
    /// transaction), with an audit row.
    async fn purged(&self, workspace: WorkspaceId, id: &str, name: &str) -> Result<(), OneError> {
        let Some(starter) = &self.starter else {
            return Err(OneError::NotConfigured(
                "the programs engine is not running".into(),
            ));
        };
        let mut tx = self
            .lookup
            .pool
            .begin()
            .await
            .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
        let kept: Option<Kept> = sqlx::query_as(
            "UPDATE p_volumes.volumes SET state = 'deleting', updated_at = now() \
             WHERE resource_id = $1 AND workspace_id = $2 AND state = 'retained' \
               AND target_id IS NOT NULL \
             RETURNING target_id, external_name, driver, node_target_id, size_gib, encrypted, \
                       key_version",
        )
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
        let Some((target, external_name, driver, node, size_gib, encrypted, key_version)) = kept
        else {
            // Never recorded (not placed when deleted), or destroyed already.
            return Ok(());
        };
        let volume = VolumeRef {
            id: id.to_owned(),
            replica: None,
            external_name: external_name
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| VolumeRef::engine_name(id, None)),
            driver: serde_json::from_value::<VolumeDriver>(Value::String(driver))
                .map_err(|e| OneError::internal(format!("volumes: {e}")))?,
            class: None,
            node,
            namespace: None,
            size_gib: u32::try_from(size_gib).unwrap_or(1),
            access: ever_one_deploy_api::volume_target::VolumeAccess::default(),
            encrypted,
            key_version: u32::try_from(key_version).unwrap_or(0),
        };
        let program = starter
            .start::<Destroy>(
                &mut tx,
                Some(id),
                &DestroyState {
                    workspace,
                    volume,
                    target: target.clone(),
                },
                StartOptions {
                    workspace: Some(workspace),
                    created_by: None,
                    on_conflict: None,
                },
            )
            .await?;
        let entry = ever_one_audit::Entry::new(&Principal::System, "volumes.destroy")
            .target(id.to_owned())
            .data(json!({ "name": name, "target": target, "program": program.id.as_str() }))
            .in_workspace(workspace);
        ever_one_audit::record(&mut tx, &entry)
            .await
            .map_err(OneError::from)?;
        tx.commit()
            .await
            .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
        Ok(())
    }
}

#[async_trait]
impl EventConsumer for Watcher {
    fn name(&self) -> &'static str {
        "volumes.destroy"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            "resource.created"
                | "resource.updated"
                | "resource.moved"
                | "resource.deleted"
                | "resource.restored"
                | "resource.purged"
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        if event.data.get("kind").and_then(Value::as_str) != Some(crate::kind::VOLUME.id) {
            return Ok(());
        }
        let Some(id) = event.data.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(workspace) = event
            .topic
            .strip_prefix("resources:")
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        match event.event_type.as_str() {
            "resource.created" | "resource.updated" | "resource.moved" => {
                self.track(workspace, id).await
            }
            "resource.deleted" => self.retain(workspace, id).await,
            "resource.restored" => self.restored(workspace, id).await,
            "resource.purged" => {
                let name = event
                    .data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.purged(workspace, id, name).await
            }
            _ => Ok(()),
        }
    }
}
