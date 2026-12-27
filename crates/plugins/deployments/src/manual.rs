//! What a person asks of a resource's releases (spec 031 / H10): a rollback (decision 18, with
//! `with_data`), a promotion into another environment (decision 19), and the
//! difference between two releases (decision 21).

use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{
    DeployOptions, DeployOrder, DeploySource, DeployTrigger, Lifecycle, RollbackOptions,
};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::TargetKind;
use ever_one_programs::{Status, WaitReason};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::rollout::RolloutPorts as _;
use crate::store::{self, pg};
use crate::{Actor, Deps, pipelines};

/// A rollback of a resource (decision 18).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rollback {
    #[serde(default)]
    pub(crate) resource: String,
    /// The release to go back to (the one that served before the current one when absent).
    #[serde(default)]
    pub(crate) to: Option<String>,
    #[serde(default)]
    pub(crate) keep_config: bool,
    #[serde(default)]
    pub(crate) run_release_commands: bool,
    #[serde(default)]
    pub(crate) with_data: bool,
    #[serde(default)]
    pub(crate) note: Option<String>,
}

/// A promotion of a resource's release into another environment (decision 19).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Promote {
    #[serde(default)]
    pub(crate) resource: String,
    /// The target environment's name.
    #[serde(default)]
    pub(crate) to_environment: String,
    /// The release to promote (the resource's current one when absent).
    #[serde(default)]
    pub(crate) release: Option<String>,
    #[serde(default)]
    pub(crate) outside_window: bool,
    #[serde(default)]
    pub(crate) note: Option<String>,
}

fn check_note(note: Option<&String>) -> Result<(), OneError> {
    if note.is_some_and(|n| n.chars().count() > 500) {
        return Err(OneError::invalid("a note is at most 500 characters"));
    }
    Ok(())
}

fn started(requested: &ever_one_deploy_api::pipeline::Requested) -> Value {
    json!({ "deployment": requested.deployment, "program": requested.program,
            "queued": requested.queued })
}

/// Rolls `resource` back: to `to`, or to the release that served before the current one. The
/// release is deployed as it was (no build, no new release), or with `keep_config` as a new
/// release of its digests and the current configuration; `with_data` restores the snapshots the
/// deployment it rolls back from took.
pub(crate) async fn rollback(
    deps: &Deps,
    actor: &Actor,
    input: Rollback,
) -> Result<Value, OneError> {
    check_note(input.note.as_ref())?;
    let to = if let Some(to) = input.to {
        to
    } else {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        store::previous_release(&mut conn, &input.resource)
            .await?
            .ok_or_else(|| {
                OneError::conflict(
                    "no-earlier-release: the resource has served no other release; name one with `to`",
                )
            })?
    };
    let order = DeployOrder {
        workspace: actor.workspace,
        resource: input.resource.clone(),
        trigger: DeployTrigger::Rollback,
        trigger_detail: json!({ "actor": actor.principal.account(), "to": to,
                                "keep_config": input.keep_config, "with_data": input.with_data }),
        source: DeploySource::Release { id: to },
        actor: actor.principal.account(),
        options: DeployOptions {
            rollback: RollbackOptions {
                keep_config: input.keep_config,
                run_release_commands: input.run_release_commands,
                with_data: input.with_data,
            },
            note: input.note,
            ..DeployOptions::default()
        },
        key: None,
    };
    Ok(started(&pipelines::start(deps, order, "api").await?))
}

/// Promotes a release of `resource` into the same-named resource of `to_environment`: a new
/// release of its digests with the target's own configuration, deployed by the target's
/// pipeline (its windows, release commands and verification apply). Refused for a missing target
/// resource, a source environment the target does not accept, and a `gitops` target.
pub(crate) async fn promote(deps: &Deps, actor: &Actor, input: Promote) -> Result<Value, OneError> {
    check_note(input.note.as_ref())?;
    let source = deps
        .specs
        .get(&input.resource)
        .await?
        .filter(|r| r.workspace == actor.workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found("resource"))?;
    let release = input
        .release
        .clone()
        .or_else(|| source.current_release_id.clone())
        .ok_or_else(|| {
            OneError::conflict("nothing-to-promote: the resource runs no release yet")
        })?;
    let platform = crate::rollouts::Platform(deps.clone());
    let view = platform
        .release(actor.workspace, &release)
        .await?
        .filter(|v| v.resource == source.id)
        .ok_or_else(|| OneError::not_found("release"))?;
    let from_env = deps
        .catalog
        .environment(actor.workspace, &source.environment_id)
        .await?
        .ok_or_else(|| OneError::not_found("environment"))?;
    let to_env = deps
        .catalog
        .environment_named(actor.workspace, &source.project_id, &input.to_environment)
        .await?
        .ok_or_else(|| OneError::not_found("environment"))?;
    if to_env.id == from_env.id {
        return Err(OneError::invalid(
            "promote into another environment: this is the resource's own",
        ));
    }
    if !to_env.deploy.accepts_from(&from_env.name) {
        return Err(OneError::conflict(format!(
            "not-an-allowed-source: `{}` accepts promotions only from {}",
            to_env.name,
            to_env
                .deploy
                .allowed_sources
                .as_ref()
                .map(|a| a.join(", "))
                .unwrap_or_default()
        )));
    }
    let target = deps
        .catalog
        .resource_named(actor.workspace, &to_env.id, &source.name)
        .await?
        .ok_or_else(|| {
            OneError::not_found(format!(
                "resource `{}` in `{}`: create it there first",
                source.name, to_env.name
            ))
        })?;
    let placed = deps.specs.get(&target.id).await?.and_then(|r| r.placement);
    if let Some(placement) = placed
        && let Some((row, _)) = platform.target(&placement.target).await?
        && row.kind == TargetKind::Gitops
    {
        return Err(OneError::conflict(
            "gitops: a GitOps target is promoted by its branch cascade, not by a copy",
        ));
    }
    let order = DeployOrder {
        workspace: actor.workspace,
        resource: target.id.clone(),
        trigger: DeployTrigger::Promote,
        trigger_detail: json!({ "actor": actor.principal.account(), "from_release": release,
                                "from_resource": source.id, "from_environment": from_env.name }),
        source: DeploySource::Promoted {
            from: release,
            images: pipelines::images_of(&view.workload),
        },
        actor: actor.principal.account(),
        options: DeployOptions {
            outside_window: input.outside_window,
            note: input.note,
            ..DeployOptions::default()
        },
        key: None,
    };
    Ok(started(&pipelines::start(deps, order, "api").await?))
}

/// A restart, a stop or a start of `resource` (decision 8): its current release rolled out again,
/// with every replica replaced, at 0 replicas, or at the release's own replicas. No build and no
/// new release; a deployment row with trigger `restart` (its detail names the action).
pub(crate) async fn lifecycle(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
    action: Lifecycle,
) -> Result<Value, OneError> {
    let current = deps
        .specs
        .get(resource)
        .await?
        .filter(|r| r.workspace == actor.workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found("resource"))?
        .current_release_id
        .ok_or_else(|| OneError::conflict("nothing-running: the resource runs no release yet"))?;
    let order = DeployOrder {
        workspace: actor.workspace,
        resource: resource.to_owned(),
        trigger: DeployTrigger::Restart,
        trigger_detail: json!({ "actor": actor.principal.account(), "action": action.as_str() }),
        source: DeploySource::Release { id: current },
        actor: actor.principal.account(),
        options: DeployOptions {
            lifecycle: Some(action),
            ..DeployOptions::default()
        },
        key: None,
    };
    Ok(started(&pipelines::start(deps, order, "api").await?))
}

/// A person's approval (`approve`) or rejection of a deployment that waits for approval
/// (decision 22): never the requester's own, one decision per person, and, when the policy asks
/// for a recent sign-in, not from an API key. The pipeline wakes and counts.
pub(crate) async fn decide(
    deps: &Deps,
    actor: &Actor,
    deployment: &str,
    approve: bool,
    comment: Option<&str>,
) -> Result<Value, OneError> {
    let Some(programs) = &deps.programs else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    if comment.is_some_and(|c| c.chars().count() > 1000) {
        return Err(OneError::invalid("a comment is at most 1,000 characters"));
    }
    let account = actor
        .principal
        .account()
        .ok_or_else(|| OneError::Forbidden("a person approves, not the platform".into()))?
        .to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (status, requester, program, approval) =
        store::approval_of(&mut tx, actor.workspace, deployment)
            .await?
            .ok_or_else(|| OneError::not_found("deployment"))?;
    if status != "waiting_approval" {
        return Err(OneError::conflict(format!(
            "not-waiting: the deployment is `{status}`, not waiting for approval"
        )));
    }
    if requester.as_deref() == Some(account.as_str()) {
        return Err(OneError::Forbidden(
            "self-approval: you asked for this deployment; someone else decides".into(),
        ));
    }
    let recent = approval
        .as_ref()
        .and_then(|a| a.get("recent_auth_minutes"))
        .is_some_and(|v| !v.is_null());
    if recent && matches!(actor.principal, ever_one_core::Principal::ApiKey { .. }) {
        return Err(OneError::Forbidden(
            "recent-sign-in: this deployment needs a person who signed in recently, not a key"
                .into(),
        ));
    }
    if let Some(why) = refusal(deps, actor, &mut tx, deployment, approval.as_ref()).await? {
        return Err(OneError::Forbidden(why));
    }
    let decision = if approve { "approve" } else { "reject" };
    if !store::decide(&mut tx, deployment, &account, decision, comment).await? {
        return Err(OneError::conflict(
            "decided: you decided on this deployment already",
        ));
    }
    if let Some(id) = program.and_then(|p| ever_one_programs::ProgramId::parse(&p).ok()) {
        programs
            .signal(
                &mut tx,
                &id,
                if approve {
                    crate::pipeline::APPROVE
                } else {
                    crate::pipeline::REJECT
                },
            )
            .await?;
    }
    crate::audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        if approve {
            "deployment.approved"
        } else {
            "deployment.rejected"
        },
        &format!("deployment:{deployment}"),
        json!({ "comment": comment }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "deployment": deployment, "decision": decision }))
}

/// Spec 044 / H23 decision 18: whether `actor` may decide on `deployment` is the approval
/// policy's answer, against what the deployment stored when it began waiting (`approval`): the
/// rule's approvers, never a service account, a recent enough sign-in. Without a policy, a
/// holder of `deployments:approve` on the deployment decides.
async fn refusal(
    deps: &Deps,
    actor: &Actor,
    conn: &mut sqlx::PgConnection,
    deployment: &str,
    approval: Option<&Value>,
) -> Result<Option<String>, OneError> {
    use ever_one_core::Authorizer as _;
    let d = store::get(conn, actor.workspace, deployment).await?;
    let scope = crate::scope::of_deployment(deps, actor.workspace, &d).await?;
    let holds_approve = deps
        .tenancy
        .authorize_scoped(
            &actor.principal,
            actor.workspace,
            crate::pipeline::APPROVER,
            &scope,
        )
        .await
        .is_ok();
    deps.approvals
        .refusal(&ever_one_deploy_api::pipeline::DeciderQuery {
            workspace: actor.workspace,
            environment: scope.environment.clone(),
            principal: actor.principal.clone(),
            holds_approve,
            eligible: approval
                .and_then(|a| a.get("eligible"))
                .cloned()
                .unwrap_or(Value::Null),
            recent_auth_minutes: approval
                .and_then(|a| a.get("recent_auth_minutes"))
                .and_then(Value::as_u64)
                .and_then(|m| u32::try_from(m).ok()),
        })
        .await
}

/// How long a working pipeline may go without a step before the lock counts as stale.
const STALE_AFTER: time::Duration = time::Duration::minutes(30);

/// Ends the pipeline that holds `resource`'s queue when it is stuck:
/// it waits for a person (a failed automatic rollback), or it has not moved for 30 minutes. A
/// pipeline that is working is refused (cancel it instead). Audited.
pub(crate) async fn release_lock(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
) -> Result<Value, OneError> {
    let Some(programs) = &deps.programs else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    let r = deps
        .specs
        .get(resource)
        .await?
        .filter(|r| r.workspace == actor.workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found("resource"))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let open = store::open_pipelines(&mut tx, &r.id).await?;
    for (deployment, program) in open {
        let Ok(id) = ever_one_programs::ProgramId::parse(&program) else {
            continue;
        };
        let Some(view) = programs.get(&mut tx, &id).await? else {
            continue;
        };
        if !matches!(view.status, Status::Running | Status::Waiting)
            || view.wait_reason == Some(WaitReason::Queued)
        {
            continue;
        }
        let stale = time::OffsetDateTime::now_utc() - view.updated_at > STALE_AFTER;
        let stuck = view.wait_reason == Some(WaitReason::Human) || stale;
        if !stuck {
            return Err(OneError::conflict(format!(
                "working: the pipeline of `{deployment}` holds the queue and is working; cancel it instead"
            )));
        }
        programs
            .signal(&mut tx, &id, ever_one_programs::CANCEL)
            .await?;
        crate::audit(
            &mut tx,
            &actor.principal,
            actor.workspace,
            "deployment.lock_released",
            &format!("deployment:{deployment}"),
            json!({ "resource": r.id, "program": program,
                    "waited_for_a_person": view.wait_reason == Some(WaitReason::Human) }),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        return Ok(json!({ "released": deployment, "program": program }));
    }
    Err(OneError::not_found("a pipeline holding the queue"))
}

/// The difference between the releases `a` and `b` of one workspace (decision 21).
pub(crate) async fn diff(
    deps: &Deps,
    workspace: WorkspaceId,
    a: &str,
    b: &str,
) -> Result<Value, OneError> {
    let platform = crate::rollouts::Platform(deps.clone());
    let from = platform
        .release(workspace, a)
        .await?
        .ok_or_else(|| OneError::not_found("release"))?;
    let to = platform
        .release(workspace, b)
        .await?
        .ok_or_else(|| OneError::not_found("release"))?;
    let mut out = release_diff(&from.workload, &to.workload);
    if let Value::Object(map) = &mut out {
        map.insert("from".into(), json!(from.id));
        map.insert("to".into(), json!(to.id));
        map.insert("same_resource".into(), json!(from.resource == to.resource));
    }
    Ok(out)
}

/// The version numbers a secret reference pins, and nothing else of it.
fn versions(reference: &Value) -> Vec<Value> {
    fn walk(v: &Value, out: &mut Vec<Value>) {
        match v {
            Value::Object(map) => {
                for (k, v) in map {
                    if k == "version" && !v.is_null() {
                        out.push(v.clone());
                    } else {
                        walk(v, out);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|i| walk(i, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(reference, &mut out);
    out
}

/// The variables of a process, by name, as JSON.
fn env_of(process: &Value) -> BTreeMap<String, Value> {
    process
        .get("env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| Some((e.get("name")?.as_str()?.to_owned(), e.clone())))
        .collect()
}

/// One variable's change: plain values are shown; a secret or another resource's output is only
/// "changed", with the versions it pins.
fn env_change(name: &str, a: Option<&Value>, b: Option<&Value>) -> Option<Value> {
    if a == b {
        return None;
    }
    let plain = |v: Option<&Value>| v.and_then(|v| v.get("value")).cloned();
    let hidden = [a, b]
        .iter()
        .flatten()
        .any(|v| v.get("secret_ref").is_some() || v.get("resource_ref").is_some());
    let change = match (a, b) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    };
    if hidden {
        let versions = |v: Option<&Value>| {
            v.and_then(|v| v.get("secret_ref"))
                .map(versions)
                .unwrap_or_default()
        };
        return Some(json!({ "name": name, "change": change, "secret": true,
                            "versions_from": versions(a), "versions_to": versions(b) }));
    }
    Some(json!({ "name": name, "change": change, "from": plain(a), "to": plain(b) }))
}

/// The fields of a process that are compared as a whole (variables and the image apart).
const FIELDS: [&str; 13] = [
    "runtime",
    "command",
    "args",
    "ports",
    "probes",
    "resources",
    "replicas",
    "restart",
    "mounts",
    "user",
    "termination_grace_seconds",
    "files",
    "autoscale",
];

/// The named parts of two lists that were added, removed or changed.
fn parts(a: Option<&Value>, b: Option<&Value>) -> Vec<Value> {
    let by_name = |v: Option<&Value>| -> BTreeMap<String, Value> {
        v.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p.get("name")?.as_str()?.to_owned(), p.clone())))
            .collect()
    };
    let (a, b) = (by_name(a), by_name(b));
    let names: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    names
        .into_iter()
        .filter_map(|n| match (a.get(n), b.get(n)) {
            (None, Some(_)) => Some(json!({ "name": n, "change": "added" })),
            (Some(_), None) => Some(json!({ "name": n, "change": "removed" })),
            (Some(x), Some(y)) if x != y => Some(json!({ "name": n, "change": "changed" })),
            _ => None,
        })
        .collect()
}

/// What changed from `a` to `b`: per process its image, its variables (secrets as "changed"
/// only) and the fields that differ; the routes, volumes and jobs added, removed or changed. Never
/// a secret's value: a workload holds none, and a reference is shown only by its versions.
#[must_use]
pub(crate) fn release_diff(a: &Workload, b: &Workload) -> Value {
    let a = serde_json::to_value(a).unwrap_or_default();
    let b = serde_json::to_value(b).unwrap_or_default();
    let procs = |w: &Value| -> BTreeMap<String, Value> {
        w.get("processes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p.get("name")?.as_str()?.to_owned(), p.clone())))
            .collect()
    };
    let (pa, pb) = (procs(&a), procs(&b));
    let names: BTreeSet<&String> = pa.keys().chain(pb.keys()).collect();
    let mut processes = Vec::new();
    for name in names {
        match (pa.get(name), pb.get(name)) {
            (None, Some(_)) => processes.push(json!({ "name": name, "change": "added" })),
            (Some(_), None) => processes.push(json!({ "name": name, "change": "removed" })),
            (Some(x), Some(y)) => {
                let mut entry = Map::new();
                if x.get("image") != y.get("image") {
                    entry.insert(
                        "image".into(),
                        json!({ "from": x.get("image"), "to": y.get("image") }),
                    );
                }
                let (ex, ey) = (env_of(x), env_of(y));
                let vars: BTreeSet<&String> = ex.keys().chain(ey.keys()).collect();
                let env: Vec<Value> = vars
                    .into_iter()
                    .filter_map(|v| env_change(v, ex.get(v), ey.get(v)))
                    .collect();
                if !env.is_empty() {
                    entry.insert("env".into(), json!(env));
                }
                let fields: Vec<&str> = FIELDS
                    .iter()
                    .copied()
                    .filter(|f| x.get(*f) != y.get(*f))
                    .collect();
                if !fields.is_empty() {
                    entry.insert("fields".into(), json!(fields));
                }
                if !entry.is_empty() {
                    entry.insert("name".into(), json!(name));
                    entry.insert("change".into(), json!("changed"));
                    processes.push(Value::Object(entry));
                }
            }
            (None, None) => {}
        }
    }
    json!({
        "processes": processes,
        "routes": parts(a.get("routes"), b.get("routes")),
        "volumes": parts(a.get("volumes"), b.get("volumes")),
        "jobs": parts(a.get("jobs"), b.get("jobs")),
    })
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::Workload;
    use serde_json::json;

    use super::release_diff;

    fn workload(digest: &str, mode: &str, secret_version: &str, replicas: u32) -> Workload {
        serde_json::from_value(json!({ "processes": [{
            "name": "web",
            "image": { "registry": "r.test", "repository": "app", "digest": digest },
            "replicas": replicas,
            "env": [
                { "name": "MODE", "value": mode },
                { "name": "API_KEY", "secret_ref": { "name": "api-key", "pinned": [
                    { "secret": { "backend": "vault", "address": "kv/app#key", "version": secret_version } }
                ] } }
            ]
        }], "routes": [{ "name": "www", "process": "web", "port": "http", "path": "/" }] }))
        .unwrap()
    }

    #[test]
    fn a_diff_lists_what_changed_and_never_a_secret() {
        let a = workload(&format!("sha256:{}", "a".repeat(64)), "one", "3", 2);
        let b = workload(&format!("sha256:{}", "b".repeat(64)), "two", "4", 3);
        let d = release_diff(&a, &b);
        let web = &d["processes"][0];
        assert_eq!(web["name"], "web");
        assert!(
            web["image"]["to"]["digest"]
                .as_str()
                .unwrap()
                .starts_with("sha256:bbb")
        );
        assert_eq!(web["fields"], json!(["replicas"]));
        let env = web["env"].as_array().unwrap();
        let mode = env.iter().find(|e| e["name"] == "MODE").unwrap();
        assert_eq!(
            (mode["from"].as_str(), mode["to"].as_str()),
            (Some("one"), Some("two"))
        );
        let key = env.iter().find(|e| e["name"] == "API_KEY").unwrap();
        assert_eq!(key["secret"], true);
        assert_eq!(key["versions_from"], json!(["3"]));
        assert_eq!(key["versions_to"], json!(["4"]));
        let text = d.to_string();
        assert!(!text.contains("kv/app#key"), "no secret address: {text}");
        assert!(!text.contains("vault"), "no backend: {text}");
        assert!(d["routes"].as_array().unwrap().is_empty());
    }

    #[test]
    fn the_same_release_has_no_difference() {
        let a = workload(&format!("sha256:{}", "a".repeat(64)), "one", "3", 2);
        let d = release_diff(&a, &a);
        assert!(d["processes"].as_array().unwrap().is_empty(), "{d}");
    }
}
