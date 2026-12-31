//! Deployment actions for independent private Apps. A workspace key may
//! enqueue a reviewed plan. Only the requesting account's browser can
//! confirm the live placement, independently of any gateway rights decision.
use super::{Decision, PrivateApps, Reservation, denied, order};
use crate::{Deps, OneError, pipelines, store::pg};
use ever_one_deploy_api::{
    GatedAction,
    pipeline::{DeployOptions, DeployOrder, DeploySource},
};
use ever_one_plugin_api::actions::required_str;
use serde_json::{Value, json};

pub(crate) fn request_schema() -> Value {
    let digest = json!({"type":"string","minLength":71,"maxLength":71});
    let pin = json!({"type":"string","maxLength":512});
    json!({"type":"object","properties":{
        "workspace_id":{"type":"string"},"resource":{"type":"string"},
        "generation":{"type":"integer","minimum":1},"target":{"type":"string"},
        "source":{"type":"string","maxLength":512},
        "package":pin,"signature":pin,"publisher":digest,"attachment":digest,
        "document":digest,"approve_plan":digest
    },"required":["workspace_id","resource","generation","target","source","package",
         "signature","publisher","attachment","document"],"additionalProperties":false})
}

pub(crate) async fn request(
    deps: &Deps,
    cx: &crate::Actor,
    mut value: Value,
) -> Result<Value, OneError> {
    let principal = &cx.principal;
    let account = principal.account().ok_or_else(denied)?;
    if !principal.is_browser() && !matches!(principal, ever_one_core::Principal::ApiKey { .. }) {
        return Err(denied());
    }
    let consent = value
        .as_object_mut()
        .ok_or_else(denied)?
        .remove("approve_plan");
    let input: order::Input = serde_json::from_value(value).map_err(|_| denied())?;
    if input.workspace_id != cx.workspace || input.generation < 1 {
        return Err(denied());
    }
    deps.gates.check(cx.workspace, GatedAction::Deploy).await?;
    // A lost response can be retried even after the first activation. A
    // receipt identifies a request, never permission to run it again.
    if let Some(expected) = &consent {
        let hash = expected
            .as_str()
            .filter(|s| ever_one_deploy_api::workload::valid_digest(s))
            .ok_or_else(denied)?;
        if let Some(receipt) = input.receipt(deps, account, hash).await? {
            return Ok(receipt);
        }
    }
    let order = input.prepare(deps, account).await?;
    let hash = order.hash();
    let resource = &order.input.resource;
    let Some(expected) = consent else {
        return Ok(json!({"status":"planned","selection":order.input,
            "image":order.image,"plan":hash,"requires_browser":true}));
    };
    if expected != hash {
        return Err(OneError::conflict("the private App plan changed"));
    }
    let request = DeployOrder {
        workspace: cx.workspace,
        resource: resource.clone(),
        trigger: pipelines::asked_by(principal),
        trigger_detail: json!({"private_app":true,"order":hash,"package":order.input.package}),
        // The build is already pinned. The private marker is set only by
        // start_order and cannot be requested via the ordinary image path.
        source: DeploySource::Image {
            reference: order.image.clone(),
        },
        actor: Some(account),
        options: DeployOptions::default(),
        key: Some(format!("private-app:{hash}")),
    };
    let started = pipelines::start_order(deps, request, "api", Some(&order)).await?;
    Ok(
        json!({"status":"requested","plan":hash,"deployment":started.deployment,
        "program":started.program,"queued":started.queued,"replayed":started.replayed}),
    )
}

pub(crate) fn review_schema() -> Value {
    json!({"type":"object","properties":{
        "workspace_id":{"type":"string"},"resource":{"type":"string"},"deployment":{"type":"string"},
        "decision":{"type":"string","enum":["review","confirm","revoke"]},
        "publisher":{"type":"string","minLength":71,"maxLength":71},
        "hash":{"type":"string","minLength":71,"maxLength":71}
    },"required":["workspace_id","resource","deployment","decision"],"additionalProperties":false})
}

async fn decision_state(
    deps: &Deps,
    deployment: &str,
    session: &str,
    hash: &str,
) -> Result<String, OneError> {
    // Only the confirming session can withdraw. Expose no session identifiers.
    let state: Option<String> = sqlx::query_scalar(
        "SELECT CASE WHEN revoked_at IS NOT NULL THEN 'revoked'
                 WHEN session_id<>$2 THEN 'another_session'
                 WHEN decision_hash<>$3 THEN 'changed'
                 ELSE 'confirmed' END
         FROM p_deployments.private_app_claims WHERE deployment_id=$1",
    )
    .bind(deployment)
    .bind(session)
    .bind(hash)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(state.unwrap_or_else(|| "pending".to_owned()))
}

pub(crate) async fn review(
    deps: &Deps,
    cx: &crate::Actor,
    value: &Value,
) -> Result<Value, OneError> {
    let principal = &cx.principal;
    if !principal.is_browser() || value["workspace_id"] != cx.workspace.to_string() {
        return Err(denied());
    }
    let id = required_str(value, "deployment")?;
    let resource = required_str(value, "resource")?;
    let decision = required_str(value, "decision")?;
    let request = order::load(deps, cx.workspace, resource, id).await?;
    if principal.account() != Some(request.account) {
        return Err(denied());
    }
    let controller = PrivateApps::from_deps(deps);
    if decision == "revoke" {
        controller.revoke(principal, cx.workspace, id).await?;
        return Ok(json!({"status":"revoked","deployment":id}));
    }
    if !matches!(decision, "review" | "confirm") {
        return Err(denied());
    }
    let selected: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT d.program_id,d.release_id,o.rollout_id,o.question
         FROM p_deployments.private_app_orders o
         JOIN p_deployments.deployments d ON d.id=o.deployment_id
         WHERE d.id=$1 AND d.workspace_id=$2 AND d.resource_id=$3 AND d.status='deploying'
           AND o.rollout_id IS NOT NULL AND d.release_id IS NOT NULL",
    )
    .bind(id)
    .bind(cx.workspace.to_string())
    .bind(resource)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let (pipeline, release, child, question) =
        selected.ok_or_else(|| OneError::conflict("no private placement is waiting for review"))?;
    let row = Reservation {
        deployment: id.into(),
        pipeline,
        release,
        generation: request.input.generation,
    };
    let resolved = request.resolve(deps, Some(&row)).await?;
    let plan = resolved.plan(deps, &child).await?;
    let proposal = plan.proposal();
    if decision == "review" {
        controller
            .authorize(principal, &row, proposal, plan.publisher_proof())
            .await?;
        let hash = row.hash(proposal);
        let session = principal.session().ok_or_else(denied)?.to_string();
        let confirmation = decision_state(deps, id, &session, &hash).await?;
        let rights =
            ever_one_app_gateway_api::AccessSummary::of(&proposal.route.rights, &[]).rights;
        return Ok(
            json!({"status":"review","deployment":id,"selection":request.input,
            "proposal":proposal,"hash":hash,"question":question,"confirmation":confirmation,"rights":rights}),
        );
    }
    controller
        .confirm(
            &row,
            &plan,
            Decision {
                operator: principal,
                publisher: required_str(value, "publisher")?,
                hash: required_str(value, "hash")?,
            },
        )
        .await?;
    Ok(json!({"status":"confirmed","deployment":id,"question":question}))
}
