//! Private App child of the standard deployment pipeline. The parent
//! retains the resource-deploy slot while this program owns lifecycle.
use super::{PrivateApps, Reservation, denied, order};
use crate::{Deps, OneError, pipeline::PipelineState, store::pg};
use async_trait::async_trait;
use ever_one_app_release::stages::{Advance, Continue};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::valid_digest;
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use ever_one_resources_api::{
    model::Phase,
    slots::{PrivateActivation, StatusReport},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Work {
    pub deployment: String,
    pub pipeline: String,
    pub release: String,
    pub order: String,
}

pub(crate) async fn start(
    cx: &mut StepCx<'_>,
    state: &PipelineState,
    release: String,
    order: &str,
) -> Result<String, StepError> {
    let request = Work {
        deployment: state.deployment.clone(),
        pipeline: cx.id().to_string(),
        release,
        order: order.to_owned(),
    };
    let id = cx
        .start_child::<Bundle>(
            Some(&state.resource),
            &request,
            ever_one_programs::ChildOptions {
                handle_failure: true,
            },
        )
        .await?;
    Ok(id.to_string())
}

pub(crate) struct Bundle(pub Deps);

impl Work {
    fn reservation(&self, generation: i64) -> Reservation {
        Reservation {
            deployment: self.deployment.clone(),
            pipeline: self.pipeline.clone(),
            release: self.release.clone(),
            generation,
        }
    }

    /// The child attaches itself once. Never move a confirmation to another child.
    async fn reserve(
        &self,
        deps: &Deps,
        workspace: WorkspaceId,
        resource: &str,
        child: &str,
    ) -> Result<bool, OneError> {
        let ready = sqlx::query_scalar::<_, bool>(
            "WITH active AS (
                SELECT o.deployment_id, o.rollout_id FROM p_deployments.private_app_orders o
                JOIN p_deployments.deployments d ON d.id=o.deployment_id
                WHERE d.id=$2 AND d.program_id=$3 AND d.release_id=$4
                  AND d.workspace_id=$5 AND d.resource_id=$6 AND d.status='deploying'
             ), claimed AS (
                UPDATE p_deployments.private_app_orders o SET rollout_id=$1 FROM active a
                WHERE o.deployment_id=a.deployment_id AND o.rollout_id IS NULL
                RETURNING o.deployment_id
             )
             SELECT EXISTS(SELECT 1 FROM p_deployments.private_app_claims c
                 WHERE c.deployment_id=$2 AND c.rollout_id=$1)
             WHERE EXISTS(SELECT 1 FROM active WHERE rollout_id=$1) OR EXISTS(SELECT 1 FROM claimed)",
        )
        .bind(child)
        .bind(&self.deployment)
        .bind(&self.pipeline)
        .bind(&self.release)
        .bind(workspace.to_string())
        .bind(resource)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?;
        ready.ok_or_else(denied)
    }
}

fn wait(cx: &StepCx<'_>, seconds: u64) -> Flow {
    Flow::sleep(cx.now(), Duration::from_secs(seconds))
}

#[async_trait]
impl Program for Bundle {
    const KIND: &'static str = "deployments.bundle";
    type State = Work;

    fn spec(&self) -> Spec {
        Spec {
            start: "apply",
            group: Some("resource-lifecycle"),
            on_conflict: OnConflict::Queue,
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut Work) -> StepResult {
        let deps = &self.0;
        let workspace = cx.workspace().ok_or_else(denied)?;
        let resource = cx.subject().ok_or_else(denied)?;
        let child = cx.id().as_str();
        let request = order::load(deps, workspace, resource, &state.deployment).await?;
        if request.hash() != state.order || cx.label() != "apply" {
            return Err(StepError::permanent("private App order changed"));
        }
        let row = state.reservation(request.input.generation);
        if !state.reserve(deps, workspace, resource, child).await? {
            return Ok(wait(cx, 10));
        }
        let resolved = request.resolve(deps, Some(&row)).await?;
        let plan = resolved.plan(deps, child).await?;
        let controller = PrivateApps::from_deps(deps);
        let pending = controller
            .review(cx, row.clone(), plan, &deps.app_gateways)
            .await?;
        if let Some(question) = pending.question() {
            sqlx::query(
                "UPDATE p_deployments.private_app_orders SET question=$2
                 WHERE deployment_id=$1 AND question IS DISTINCT FROM $2",
            )
            .bind(&state.deployment)
            .bind(question)
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
        }
        let journal = deps.app_stages.journal()?;
        match pending
            .advance(
                &resolved.release,
                &state.release,
                &state.deployment,
                journal.as_ref(),
            )
            .await
        {
            Advance::Applied(_, _) => Ok(Flow::next("apply")),
            Advance::Stopped(_, reason) => match reason.go_on {
                Continue::Retry => Ok(wait(cx, 5)),
                Continue::Person if reason.code == "private_gateway_review" => Ok(wait(cx, 10)),
                _ => Err(StepError::permanent(reason.code)),
            },
            Advance::Live(facts) => {
                // A stored receipt alone never moves the pointer.
                let Some(version) = pending.confirmed().await? else {
                    return Ok(wait(cx, 5));
                };
                deps.releases
                    .activate_private(PrivateActivation {
                        workspace,
                        resource,
                        generation: row.generation,
                        deployment: &state.deployment,
                        release: &state.release,
                    })
                    .await?;
                deps.releases
                    .report_status(StatusReport {
                        resource_id: resource.into(),
                        phase: Phase::Running,
                        observed_generation: Some(row.generation),
                        release_id: Some(state.release.clone()),
                        condition: None,
                    })
                    .await?;
                Flow::done(
                    &json!({"live":true,"release":state.release,"deployment":state.deployment,
                    "privateOrder":state.order,"receipt":facts.digest,"version":version}),
                )
            }
        }
    }
}

pub(crate) fn confirmed(outcome: Option<&Value>, state: &PipelineState, release: &str) -> bool {
    let (Some(o), Some(order)) = (outcome, &state.private_order) else {
        return false;
    };
    o["live"] == true
        && o["deployment"] == state.deployment
        && o["release"] == release
        && o["privateOrder"].as_str() == Some(order)
        && o["version"].as_u64().is_some_and(|v| v > 0)
        && o["receipt"].as_str().is_some_and(valid_digest)
}

pub(crate) async fn check_live(
    deps: &Deps,
    state: &PipelineState,
    release: &str,
) -> Result<(), OneError> {
    let request = order::load(deps, state.workspace, &state.resource, &state.deployment).await?;
    if state.private_order.as_deref() != Some(&request.hash()) {
        return Err(denied());
    }
    let current = deps.specs.get(&state.resource).await?.ok_or_else(denied)?;
    if current.workspace != state.workspace
        || current.deleted
        || current.generation != request.input.generation
        || current.current_release_id.as_deref() != Some(release)
    {
        return Err(denied());
    }
    Ok(())
}
