//! `databases.bootstrap` (spec 035 / H14): once a database's rollout onto a
//! node succeeds, its driver's bootstrap ops (the logical databases, `REVOKE CONNECT` from
//! `PUBLIC`, the monitoring login) and the ops that make every role in force (groups, both slots'
//! logins, grants) run in its process through the target's `exec` ([`crate::ops`]). Every op may
//! run again, so each successful rollout runs them all.
//!
//! A database on a cluster or a `GitOps` target is the operator's (its roles are the
//! `Cluster`'s `managed.roles`), and one attached into the fleet's shared cluster is the fleet's:
//! neither runs here. A failed op fails the program with its redacted output; a database not
//! running yet, or credentials not written yet, are waited for.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_database_engine_api::{DbSpec, Mode, RoleDiff};
use ever_one_deploy_api::workload_target::{Subject, TargetKind, TargetRow};
use ever_one_plugin_api::EventConsumer;
use ever_one_programs::{
    Flow, OnConflict, Program, Spec, StartOptions, Starter, StepCx, StepError, StepResult,
};
use ever_one_resources_api::ResourceSpecs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::credentials::{Place, backend_of};
use crate::ops::{OpFailure, Runner};

/// The program's kind.
pub(crate) const KIND: &str = "databases.bootstrap";

/// What the program remembers: the database, by id (never a value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) resource: String,
}

/// The program.
pub(crate) struct Bootstrap {
    pub(crate) specs: ResourceSpecs,
    pub(crate) runner: Runner,
}

#[async_trait]
impl Program for Bootstrap {
    const KIND: &'static str = KIND;
    type State = State;

    fn spec(&self) -> Spec {
        Spec {
            start: "run",
            group: Some("database-ops"),
            max_attempts: 20,
            hard_deadline: Some(Duration::from_hours(2)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut State) -> StepResult {
        match cx.label() {
            "run" => self.run(state).await,
            other => Err(StepError::permanent(format!("no step `{other}`"))),
        }
    }
}

impl Bootstrap {
    async fn run(&self, state: &State) -> StepResult {
        let snapshot = match self.specs.get(&state.resource).await {
            Ok(Some(s)) if !s.deleted && s.kind == crate::kind::DATABASE.id => s,
            Ok(_) => return Flow::done(&json!({ "ran": false, "why": "gone" })),
            Err(e) => return Err(StepError::transient(e)),
        };
        let Ok(spec) = serde_json::from_value::<DbSpec>(snapshot.spec.clone()) else {
            return Flow::done(&json!({ "ran": false, "why": "the spec does not read" }));
        };
        if spec.mode == Mode::Attach {
            return Flow::done(&json!({ "ran": false, "why": "attached: the fleet's" }));
        }
        let Some(target) = snapshot.placement.as_ref().map(|p| p.target.clone()) else {
            return Flow::done(&json!({ "ran": false, "why": "not placed" }));
        };
        let row = self
            .runner
            .directory
            .resolve(&target)
            .await
            .map_err(StepError::transient)?;
        if let Some(why) = row.as_ref().and_then(not_here) {
            return Flow::done(&json!({ "ran": false, "why": why }));
        }
        let Some(driver) = crate::drivers().get(&spec.engine) else {
            return Err(StepError::permanent(format!(
                "no driver of `{}` is installed here",
                spec.engine
            )));
        };
        let place = Place {
            workspace: snapshot.workspace,
            project: &snapshot.project_id,
            environment: &snapshot.environment,
            resource: &snapshot.name,
            cluster_namespace: None,
            backend: backend_of(&spec),
        };
        let db = crate::kind::context(&spec, place);
        let mut ops = driver.bootstrap_ops(&spec, &db);
        let roles = RoleDiff::create(&spec.roles_in_force(&snapshot.name));
        ops.extend(
            driver
                .role_ops(&spec, &db, &roles)
                .map_err(|p| StepError::permanent(format!("{p:?}")))?,
        );
        let subject = Subject::new(
            snapshot.workspace,
            snapshot.project_id.clone(),
            snapshot.environment_id.clone(),
            snapshot.id.clone(),
        );
        match self.runner.run(&target, &subject, &spec, &ops).await {
            Ok(()) => Flow::done(&json!({ "ran": true, "ops": ops.len() })),
            Err(OpFailure::Transient(why)) => Err(StepError::transient(why)),
            Err(OpFailure::Refused(why)) => Err(StepError::permanent(why)),
        }
    }
}

/// Why a database on `target` is not bootstrapped here: a cluster's or a `GitOps` target's is the
/// operator's (its roles are the `Cluster`'s `managed.roles`), and a target without `exec` (a
/// node, until its agent runs a command in a process: H04 decision 12 and H18) cannot run an op.
pub(crate) fn not_here(target: &TargetRow) -> Option<&'static str> {
    if matches!(target.kind, TargetKind::Kubernetes | TargetKind::Gitops) {
        Some("the operator's")
    } else if !target.capabilities.exec {
        Some("the target runs no command in a process (`exec`) yet")
    } else {
        None
    }
}

/// `databases.bootstrap`'s trigger: a database's rollout that succeeded starts the program, the
/// last one superseding a program still running for it (a rollout announced twice runs its ops
/// twice, which they bear).
pub(crate) struct Trigger {
    pub(crate) pool: PgPool,
    pub(crate) starter: Starter,
    pub(crate) specs: ResourceSpecs,
}

#[async_trait]
impl EventConsumer for Trigger {
    fn name(&self) -> &'static str {
        "databases.bootstrap"
    }

    /// A pipeline's rollout ends `deployment.succeeded`; a rollout started on its own says
    /// `deployment.updated` with the status `ready` (the deployments plugin's two paths).
    fn wants(&self, event_type: &str) -> bool {
        matches!(event_type, "deployment.succeeded" | "deployment.updated")
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        if event.event_type == "deployment.updated"
            && event.data.get("status").and_then(Value::as_str) != Some("ready")
        {
            return Ok(());
        }
        let Some(workspace) = event
            .topic
            .strip_prefix("deployments:")
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let Some(resource) = event.data.get("resource_id").and_then(Value::as_str) else {
            return Ok(());
        };
        let snapshot = match self.specs.get(resource).await {
            Ok(Some(s)) => s,
            Ok(None) | Err(OneError::NotConfigured(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if snapshot.deleted
            || snapshot.kind != crate::kind::DATABASE.id
            || snapshot.workspace != workspace
        {
            return Ok(());
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| OneError::Internal(e.to_string()))?;
        self.starter
            .start::<Bootstrap>(
                &mut tx,
                Some(resource),
                &State {
                    resource: resource.to_owned(),
                },
                StartOptions {
                    workspace: Some(workspace),
                    created_by: Some("system".to_owned()),
                    on_conflict: Some(OnConflict::Supersede),
                },
            )
            .await?;
        tx.commit()
            .await
            .map_err(|e| OneError::Internal(e.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload_target::{TargetKind, TargetRow};

    use super::not_here;

    /// Ops run only where the target runs a command in a process; a cluster's or a `GitOps`
    /// target's database is the operator's.
    #[test]
    fn ops_run_only_on_a_target_with_exec() {
        let mut node = TargetRow::new("tgt_1", TargetKind::Node, "box");
        assert!(
            not_here(&node).unwrap().contains("exec"),
            "a node without exec"
        );
        node.capabilities.exec = true;
        assert_eq!(not_here(&node), None);
        for kind in [TargetKind::Kubernetes, TargetKind::Gitops] {
            let mut row = TargetRow::new("tgt_2", kind, "c");
            row.capabilities.exec = true;
            assert_eq!(not_here(&row), Some("the operator's"), "{kind:?}");
        }
    }
}
