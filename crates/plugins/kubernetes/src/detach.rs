//! `kubernetes.detach` (spec 028 / H07 decision 26, A-H07-18): a workspace lets go of an attached
//! cluster.
//!
//! - `leave` (the default): Ever One stops reaching the cluster and forgets it; every workload it
//!   placed there keeps running, untouched. Nothing is written to the cluster.
//! - `remove`: every resource Ever One runs there is destroyed first (its inventory, never a
//!   volume claim), then the cluster is forgotten. Only after the person has answered the export
//!   offer: the request carries `export: exported | declined`, and without it nothing starts.
//!
//! The program (`cluster-lifecycle`, refused while an attach of the same cluster runs) has three
//! steps: `start` → `remove` (only for `remove`) → `tombstone` (the target leaves the registry,
//! the row is marked detached, one `kubernetes.cluster_changed` event says `detached`). Metering
//! and the cluster agent are not built yet, so there is nothing to stop or uninstall.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, TargetCx, TargetKind, TargetRow, WorkloadTarget,
};
use ever_one_plugin_api::ActionContext;
use ever_one_programs::{CANCEL, Flow, Program, SignalSpec, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapter::KubernetesTarget;
use crate::store;
use crate::{Deps, connection};

/// How a detach ends for what runs on the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    /// Workloads keep running; Ever One forgets the cluster.
    #[default]
    Leave,
    /// Every resource Ever One runs there is destroyed first.
    Remove,
}

/// The action's input.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DetachInput {
    pub(crate) cluster: String,
    #[serde(default)]
    pub(crate) mode: Mode,
    /// The answer to the export offer (`exported` or `declined`); `remove` needs it.
    #[serde(default)]
    pub(crate) export: Option<String>,
}

/// What the program remembers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DetachState {
    pub(crate) target: String,
    pub(crate) mode: Mode,
    /// Keys of this detach's destroys are derived from it (a later detach of a cluster attached
    /// again under the same id destroys again).
    pub(crate) nonce: String,
    /// Resources destroyed so far (`remove`).
    #[serde(default)]
    pub(crate) removed: Vec<String>,
}

/// The program.
pub(crate) struct Detach(pub(crate) Arc<OnceLock<Deps>>);

const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, "kubernetes:manage")];

/// Starts a detach; answers the program's id.
///
/// # Errors
/// `invalid-input` for `remove` without the export answer; not found for an unknown cluster;
/// conflict while an attach of it runs.
pub(crate) async fn detach(
    deps: &Deps,
    cx: &ActionContext,
    input: DetachInput,
) -> Result<Value, OneError> {
    if input.mode == Mode::Remove
        && !matches!(input.export.as_deref(), Some("exported" | "declined"))
    {
        return Err(OneError::invalid(
            "export-first: `remove` destroys every resource Ever One runs on the cluster. Export them first (each resource's export) and answer `export: exported`, or answer `export: declined`",
        ));
    }
    let cluster = store::get(&deps.pool, cx.workspace, &input.cluster).await?;
    let programs = deps
        .programs
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("programs are not running".into()))?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "kubernetes.cluster_detach_started",
        &cluster.target_id,
        json!({ "name": cluster.name, "mode": input.mode, "export": input.export }),
    )
    .await?;
    let started = programs
        .start::<Detach>(
            &mut tx,
            Some(&cluster.target_id),
            &DetachState {
                target: cluster.target_id.clone(),
                mode: input.mode,
                nonce: time::OffsetDateTime::now_utc()
                    .unix_timestamp_nanos()
                    .to_string(),
                removed: Vec::new(),
            },
            ever_one_programs::StartOptions {
                workspace: Some(cx.workspace),
                created_by: cx.principal.account().map(|a| a.to_string()),
                on_conflict: None,
            },
        )
        .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(json!({ "cluster": cluster.target_id, "mode": input.mode,
               "program": started.id.to_string() }))
}

fn adapter(deps: &Deps) -> KubernetesTarget {
    let cell = OnceLock::new();
    let _ = cell.set(deps.clone());
    KubernetesTarget::new(Arc::new(connection::Attached(Arc::new(cell))))
}

#[async_trait::async_trait]
impl Program for Detach {
    const KIND: &'static str = "kubernetes.detach";
    type State = DetachState;

    fn spec(&self) -> Spec {
        Spec {
            group: Some("cluster-lifecycle"),
            on_conflict: ever_one_programs::OnConflict::Refuse,
            signals: SIGNALS,
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut DetachState) -> StepResult {
        let deps = self
            .0
            .get()
            .ok_or_else(|| StepError::transient("the kubernetes plugin is not started"))?
            .clone();
        let Some(cluster) = store::by_target(cx.pool(), &state.target).await? else {
            return Flow::done(&json!({ "target": state.target, "detached": true }));
        };
        match cx.label() {
            "start" => Ok(Flow::next(match state.mode {
                Mode::Leave => "tombstone",
                Mode::Remove => "remove",
            })),
            "remove" => {
                let adapter = adapter(&deps);
                let row = TargetRow::new(&cluster.target_id, TargetKind::Kubernetes, &cluster.name);
                let placed = adapter.placed(&row).await.map_err(|e| {
                    if e.may_pass() {
                        StepError::transient(e.to_string())
                    } else {
                        StepError::needs_human(e.to_string())
                    }
                })?;
                for subject in placed {
                    let key = IdempotencyKey::derived(&format!(
                        "kubernetes.detach:{}:{}:{}",
                        state.nonce,
                        subject.resource,
                        subject.instance.as_deref().unwrap_or("")
                    ));
                    adapter
                        .destroy(&TargetCx::new(), &row, &subject, key)
                        .await
                        .map_err(|e| StepError::transient(e.to_string()))?;
                    state.removed.push(subject.resource.clone());
                }
                Ok(Flow::next("tombstone"))
            }
            "tombstone" => {
                deps.directory
                    .remove(&state.target)
                    .await
                    .map_err(|e| StepError::transient(e.to_string()))?;
                let tx = cx.tx().await?;
                store::mark_detached(tx, &state.target).await?;
                store::announce(tx, &cluster, "detached").await?;
                cx.audit(
                    "kubernetes.cluster_detached",
                    json!({ "name": cluster.name, "mode": state.mode, "removed": state.removed }),
                )
                .await?;
                Flow::done(&json!({ "target": state.target, "mode": state.mode,
                                    "removed": state.removed }))
            }
            other => Err(StepError::permanent(format!(
                "kubernetes.detach has no step `{other}`"
            ))),
        }
    }
}
