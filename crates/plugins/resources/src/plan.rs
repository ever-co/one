//! `resources.plan` (spec 024 / H03, A-H03-8): what rolling a resource out would change on its
//! target, and nothing else. The dry run compiles the workload a release would hold (or reads an
//! existing release), asks the target's adapter what runs there now and what applying would
//! change, and answers with that plan. It writes no row, cuts no release and never calls
//! `apply`: an adapter's `observe` and `plan` only read.

use ever_one_core::OneError;
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{Subject, TargetCx};
use ever_one_resources_api::ids;
use ever_one_resources_api::model::PlacementSpec;
use ever_one_resources_api::slots::SpecRelease;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{self, Actor};
use crate::releases;

/// The input of `resources.plan`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanResource {
    pub(crate) resource: String,
    /// Plan the rollout of this existing release (a rollback's preview) instead of the spec as
    /// it stands.
    #[serde(default)]
    pub(crate) release: Option<String>,
}

/// The dry run.
pub(crate) async fn plan(
    deps: &Deps,
    actor: &Actor,
    input: PlanResource,
) -> Result<Value, OneError> {
    let resource = ops::get_resource(deps, actor, &input.resource).await?;
    // Before the placement: a resource managed elsewhere has none, and that is not why nothing
    // rolls out.
    releases::no_release_of_managed_elsewhere(deps, &resource)?;
    let placement = resource
        .placement
        .as_ref()
        .and_then(|v| PlacementSpec::parse(v).ok())
        .ok_or_else(|| {
            OneError::Conflict(format!(
                "not-placed: `{}` has no placement; place it on a target first",
                resource.name
            ))
        })?;
    // The placement was validated when it was set (the workspace's own target, or a platform
    // target offered to it); the registry answers for the row as it is now.
    let target = deps
        .targets
        .resolve(&placement.target)
        .await?
        .ok_or_else(|| {
            OneError::Conflict(format!(
                "target-gone: the target `{}` no longer exists; move the resource",
                placement.target
            ))
        })?;
    let adapter = deps.adapters.require(target.kind)?;
    let (workload, release): (Workload, Option<String>) = if let Some(id) = &input.release {
        let release = releases::get_one(deps, actor, id).await?;
        if release.resource_id != resource.id {
            return Err(OneError::not_found("release"));
        }
        let workload = serde_json::from_value(release.workload)
            .map_err(|_| OneError::internal("a stored release's workload does not parse"))?;
        (workload, Some(release.id))
    } else {
        // The id a release would get: the workload carries it (`EVER_ONE_RELEASE`), so the plan
        // shows what the next rollout really does. Nothing is stored under it.
        let id = ids::new_id(ids::RELEASE);
        let request = SpecRelease {
            resource_id: resource.id.clone(),
            reason: Some("plan".into()),
            created_by: actor.account,
            ..SpecRelease::default()
        };
        let (workload, _) = releases::Store(deps.clone())
            .compile(&resource, &id, &request)
            .await?;
        (workload, None)
    };
    let subject = Subject::new(
        actor.workspace,
        resource.project_id.clone(),
        resource.environment_id.clone(),
        resource.id.clone(),
    );
    let mut cx = TargetCx::new();
    if let Some(account) = actor.account {
        cx = cx.with_actor(account);
    }
    let observed = adapter.observe(&cx, &target, &subject).await?;
    let plan = adapter.plan(&cx, &target, &workload, &observed).await?;
    Ok(json!({
        "resource": resource.id,
        "target": { "id": target.id, "name": target.name, "kind": target.kind },
        "release": release,
        "current_release": resource.current_release_id,
        "generation": resource.generation,
        "observed_generation": resource.observed_generation,
        "summary": plan.summary(),
        "noop": plan.is_noop(),
        "disruptive": plan.is_disruptive(),
        "plan": plan,
    }))
}
