//! A volume where it lives: the `volume` resource, the target it is placed on, that target's
//! volume adapter, and the [`VolumeRef`] the adapter's verbs take (spec 034 / H13 decision 3).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::volume_target::{
    Snapshot, SnapshotSpec, VolumeDriver, VolumeRef, VolumeTarget, VolumeTargets,
};
use ever_one_deploy_api::workload_target::{
    TargetCx, TargetDirectory, TargetError, TargetKind, TargetRow,
};
use ever_one_resources_api::ResourceSpecs;
use ever_one_resources_api::slots::ResourceSnapshot;
use sqlx::PgPool;

use crate::kind;
use crate::snapshots::SnapshotTarget;

/// What finds a volume's target.
#[derive(Clone)]
pub(crate) struct Lookup {
    pub(crate) pool: PgPool,
    pub(crate) specs: ResourceSpecs,
    pub(crate) directory: TargetDirectory,
    pub(crate) targets: VolumeTargets,
}

/// A volume on its target.
pub(crate) struct Placed {
    /// The `volume` resource.
    pub(crate) resource: ResourceSnapshot,
    /// The target it is placed on.
    pub(crate) row: TargetRow,
    /// That target's volume verbs.
    pub(crate) adapter: Arc<dyn VolumeTarget>,
    /// The volume, as the verbs take it.
    pub(crate) volume: VolumeRef,
}

/// What a volume's row in `p_volumes.volumes` says, once there is one: its driver, its name on
/// the target and its key's version.
type Known = (String, Option<String>, i32);

impl Lookup {
    /// The volume `resource_id` of `workspace` (any workspace's for `None`, the platform's own
    /// passes) on the target it is placed on.
    ///
    /// # Errors
    /// `not_found` when there is no such volume (another kind, another workspace's, deleted);
    /// `invalid` when it is not placed, its target is gone or no adapter here holds volumes there;
    /// storage failures.
    pub(crate) async fn placed(
        &self,
        workspace: Option<WorkspaceId>,
        resource_id: &str,
    ) -> Result<Placed, OneError> {
        self.placed_as(workspace, resource_id, false).await
    }

    /// The volume `resource_id` of `workspace` while it is a tombstone (H01 decision 11), on the
    /// target it was placed on: what its purge destroys.
    ///
    /// # Errors
    /// As [`Lookup::placed`], for a volume that is not deleted too.
    pub(crate) async fn tombstoned(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<Placed, OneError> {
        self.placed_as(Some(workspace), resource_id, true).await
    }

    /// The target `target_id` and its volume verbs, for a volume whose resource is gone.
    ///
    /// # Errors
    /// `not_found` when the target is gone; `invalid` when no adapter here holds volumes there.
    pub(crate) async fn target(
        &self,
        target_id: &str,
    ) -> Result<(TargetRow, Arc<dyn VolumeTarget>), OneError> {
        let row = self
            .directory
            .resolve(target_id)
            .await?
            .ok_or_else(|| OneError::not_found(format!("target {target_id}")))?;
        let adapter = self.targets.get(row.kind).ok_or_else(|| {
            OneError::invalid(format!(
                "no adapter holds volumes on {:?} targets here",
                row.kind
            ))
        })?;
        Ok((row, adapter))
    }

    async fn placed_as(
        &self,
        workspace: Option<WorkspaceId>,
        resource_id: &str,
        deleted: bool,
    ) -> Result<Placed, OneError> {
        let resource = self
            .specs
            .get(resource_id)
            .await?
            .filter(|r| r.kind == "volume" && r.deleted == deleted)
            .filter(|r| workspace.is_none_or(|w| r.workspace == w))
            .ok_or_else(|| OneError::not_found(format!("volume {resource_id}")))?;
        let placement = resource.placement.as_ref().ok_or_else(|| {
            OneError::invalid(format!(
                "the volume `{}` is not placed on a target: deploy it first",
                resource.name
            ))
        })?;
        let row = self
            .directory
            .resolve(&placement.target)
            .await?
            .ok_or_else(|| OneError::invalid("the target the volume is placed on is gone"))?;
        let adapter = self.targets.get(row.kind).ok_or_else(|| {
            OneError::invalid(format!(
                "no adapter holds volumes on {:?} targets here",
                row.kind
            ))
        })?;
        let known: Option<Known> = sqlx::query_as(
            "SELECT driver, external_name, key_version FROM p_volumes.volumes \
             WHERE resource_id = $1",
        )
        .bind(&resource.id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
        let volume = volume_ref(&resource, &row, known);
        Ok(Placed {
            resource,
            row,
            adapter,
            volume,
        })
    }
}

/// The [`VolumeRef`] of `resource` on `row`: its settings from its spec, its driver, name and key
/// version from its row when it has one. Without a row, the driver is the one the
/// target's adapter compiles the volume to: a claim on Kubernetes, the fake's own, and on a node
/// `image` for an encrypted volume and `dir` for another (decision 6; the node's
/// verbs name the volume, not its driver, so a volume a node holds as `image` answers as well).
pub(crate) fn volume_ref(
    resource: &ResourceSnapshot,
    row: &TargetRow,
    known: Option<Known>,
) -> VolumeRef {
    let settings = kind::settings(&resource.spec);
    let (driver, external_name, key_version) = known.unwrap_or_default();
    let driver =
        serde_json::from_value(serde_json::Value::String(driver)).unwrap_or(match row.kind {
            TargetKind::Kubernetes | TargetKind::Gitops => VolumeDriver::Pvc,
            TargetKind::Fake => VolumeDriver::Fake,
            _ if settings.encrypted => VolumeDriver::Image,
            _ => VolumeDriver::Dir,
        });
    VolumeRef {
        external_name: external_name
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| VolumeRef::engine_name(&resource.id, None)),
        id: resource.id.clone(),
        replica: None,
        driver,
        class: settings.class,
        node: (row.kind == TargetKind::Node).then(|| row.id.clone()),
        namespace: None,
        size_gib: settings.size_gib,
        access: settings.access,
        encrypted: settings.encrypted,
        key_version: u32::try_from(key_version).unwrap_or(0),
    }
}

/// A volume's target as the snapshot service takes it ([`SnapshotTarget`]), keeping how the last
/// verb failed, so a program can tell an unreachable target (wait for it) from a refusal (end).
pub(crate) struct Through<'a> {
    pub(crate) placed: &'a Placed,
    pub(crate) failed: std::sync::Mutex<Option<TargetError>>,
}

impl<'a> Through<'a> {
    pub(crate) const fn new(placed: &'a Placed) -> Self {
        Self {
            placed,
            failed: std::sync::Mutex::new(None),
        }
    }

    /// How the last verb failed, if it did.
    pub(crate) fn failure(&self) -> Option<TargetError> {
        self.failed.lock().ok().and_then(|mut f| f.take())
    }

    fn keep(&self, e: TargetError) -> String {
        let words = e.to_string();
        if let Ok(mut failed) = self.failed.lock() {
            *failed = Some(e);
        }
        words
    }
}

#[async_trait]
impl SnapshotTarget for Through<'_> {
    async fn snapshot(&self, spec: &SnapshotSpec) -> Result<Snapshot, String> {
        let p = self.placed;
        p.adapter
            .snapshot(&TargetCx::new(), &p.row, &p.volume, spec)
            .await
            .map_err(|e| self.keep(e))
    }

    async fn delete(&self, snapshot: &Snapshot) -> Result<(), String> {
        let p = self.placed;
        p.adapter
            .delete_snapshot(&TargetCx::new(), &p.row, &p.volume, snapshot)
            .await
            .map_err(|e| self.keep(e))
    }
}
