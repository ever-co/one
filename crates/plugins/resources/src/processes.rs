//! `resources.processes` (spec 026 / H05): the resource page's process list. For each process
//! of the resource's current release, what its target runs now: replicas asked for and ready,
//! restarts, how it last ended, where it stands, the target's conditions (its health), and the
//! limits the release gives it. It asks the target's adapter (`observe`, a read) and writes
//! nothing; a process the target runs that the release no longer names is listed too, after the
//! release's.

use ever_one_core::OneError;
use ever_one_deploy_api::workload::{Process, Workload};
use ever_one_deploy_api::workload_target::{ProcessObserved, Subject, TargetCx};
use ever_one_resources_api::model::PlacementSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{self, Actor};
use crate::releases;

/// The input of `resources.processes`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProcessesOf {
    pub(crate) resource: String,
}

/// The list. A resource with no placement has none (`target` is null); a target its adapter
/// cannot reach is the adapter's error.
pub(crate) async fn processes(
    deps: &Deps,
    actor: &Actor,
    input: ProcessesOf,
) -> Result<Value, OneError> {
    let resource = ops::get_resource(deps, actor, &input.resource).await?;
    let Some(placement) = resource
        .placement
        .as_ref()
        .and_then(|v| PlacementSpec::parse(v).ok())
    else {
        return Ok(json!({
            "resource": resource.id,
            "target": null,
            "release": resource.current_release_id,
            "processes": [],
        }));
    };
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
    let workload: Option<Workload> = match &resource.current_release_id {
        Some(id) => {
            let release = releases::get_one(deps, actor, id).await?;
            serde_json::from_value(release.workload).ok()
        }
        None => None,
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
    let declared: &[Process] = workload.as_ref().map_or(&[], |w| w.processes.as_slice());
    let mut rows: Vec<Value> = declared
        .iter()
        .map(|p| row(&p.name, Some(p), observed.process(&p.name)))
        .collect();
    rows.extend(
        observed
            .processes
            .iter()
            .filter(|o| !declared.iter().any(|p| p.name == o.name))
            .map(|o| row(&o.name, None, Some(o))),
    );
    Ok(json!({
        "resource": resource.id,
        "target": { "id": target.id, "name": target.name, "kind": target.kind },
        "release": resource.current_release_id,
        "processes": rows,
    }))
}

/// One process: what the release asks of it (`declared`) and what the target runs (`observed`).
fn row(name: &str, declared: Option<&Process>, observed: Option<&ProcessObserved>) -> Value {
    json!({
        "name": name,
        "image": declared.map(|p| p.image.reference()),
        "declared": declared.is_some(),
        "replicas": {
            "desired": observed.map_or_else(
                || declared.map_or(0, |p| p.replicas),
                |o| o.desired_replicas,
            ),
            "ready": observed.map_or(0, |o| o.ready_replicas),
        },
        "replacing": observed
            .and_then(|o| o.previous.as_ref())
            .map(|p| json!({ "ready": p.ready_replicas })),
        "restarts": observed.map_or(0, |o| o.restarts),
        "last_exit": observed.and_then(|o| o.last_exit.as_ref()),
        "state": observed.map_or_else(|| json!("absent"), |o| json!(o.state)),
        "conditions": observed.map_or_else(Vec::new, |o| o.conditions.clone()),
        "limits": declared.map(|p| json!({
            "cpu_millis": p.resources.cpu_millis,
            "memory_mib": p.resources.memory_mib,
        })),
    })
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload_target::{
        Condition, ExitInfo, PreviousDefinition, ProcessObserved, ProcessState,
    };
    use serde_json::json;

    use super::row;

    #[test]
    fn a_row_says_what_runs_and_what_is_asked() {
        let observed = ProcessObserved {
            name: "web".into(),
            spec_hash: Some("h2".into()),
            template_hash: None,
            desired_replicas: 2,
            ready_replicas: 1,
            previous: Some(PreviousDefinition {
                spec_hash: Some("h1".into()),
                image_digest: None,
                ready_replicas: 1,
            }),
            image_digest: None,
            restarts: 3,
            last_exit: Some(ExitInfo {
                code: 137,
                reason: Some("oom-killed".into()),
            }),
            state: ProcessState::NotReady,
            conditions: vec![Condition {
                kind: "ready".into(),
                status: false,
                reason: None,
                message: None,
            }],
        };
        let r = row("web", None, Some(&observed));
        assert_eq!(r["replicas"], json!({ "desired": 2, "ready": 1 }));
        assert_eq!(r["restarts"], 3);
        assert_eq!(r["last_exit"]["reason"], "oom-killed");
        assert_eq!(r["state"], "not-ready");
        assert_eq!(r["replacing"], json!({ "ready": 1 }));
        assert_eq!(r["declared"], false);
        assert!(r["limits"].is_null());

        // Asked for, not running: absent, nothing ready.
        let none = row("worker", None, None);
        assert_eq!(none["state"], "absent");
        assert_eq!(none["replicas"], json!({ "desired": 0, "ready": 0 }));
    }
}
