//! The render preview `kubernetes.render` (spec 028 §5): what a release of a resource
//! becomes on an attached cluster, rendered as an apply renders it, writing nothing.
//!
//! The resource, its placement and its release come from the resource model's own slots
//! (`ResourceSpecs` for the resource and its placement, `ResourceCatalog` for the release's
//! workload), so the preview needs nothing from the deployments plugin. A
//! release holds no secret value (spec 022), so neither does what the preview answers.

use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::Subject;
use ever_one_plugin_api::ActionContext;
use serde_json::{Value, json};

use crate::{Deps, connection, store};

/// `kubernetes.render`: `resource`, and optionally `release` (default: the one it runs now) and
/// `cluster` (default: the cluster it is placed on).
///
/// # Errors
/// The resource, the release or the cluster is not this workspace's; the resource has no
/// release or no placement and none is named; the render refuses part of the workload.
pub(crate) async fn render(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let id = input
        .get("resource")
        .and_then(Value::as_str)
        .ok_or_else(|| OneError::invalid("invalid-input: `resource` is required"))?;
    let snapshot = deps
        .specs
        .get(id)
        .await?
        .filter(|s| s.workspace == cx.workspace && !s.deleted)
        .ok_or_else(|| OneError::not_found(format!("resource `{id}`")))?;
    let release_id = match input.get("release").and_then(Value::as_str) {
        Some(release) => release.to_owned(),
        None => snapshot.current_release_id.clone().ok_or_else(|| {
            OneError::invalid(
                "invalid-input: the resource has no release yet; name one with `release`",
            )
        })?,
    };
    let release = deps
        .catalog
        .release(cx.workspace, &release_id)
        .await?
        .filter(|r| r.resource_id == snapshot.id)
        .ok_or_else(|| OneError::not_found(format!("release `{release_id}` of `{id}`")))?;
    let cluster = if let Some(cluster) = input.get("cluster").and_then(Value::as_str) {
        store::get(&deps.pool, cx.workspace, cluster).await?
    } else {
        let placed = snapshot.placement.as_ref().ok_or_else(|| {
            OneError::invalid(
                "invalid-input: the resource is not placed; name a cluster with `cluster`",
            )
        })?;
        store::get(&deps.pool, cx.workspace, &placed.target)
            .await
            .map_err(|_| {
                OneError::invalid(format!(
                    "invalid-input: the resource is placed on `{}`, which is not an attached cluster of this workspace; name one with `cluster`",
                    placed.target
                ))
            })?
    };
    let subject = Subject::new(
        snapshot.workspace,
        snapshot.project_id.clone(),
        snapshot.environment_id.clone(),
        snapshot.id.clone(),
    );
    let (namespace, objects) =
        connection::preview(deps, &cluster, &subject, &release.workload).await?;
    let objects: Vec<&Value> = objects.objects().iter().map(|o| &o.body).collect();
    Ok(json!({
        "resource": snapshot.id,
        "release": release.id,
        "cluster": cluster.target_id,
        "namespace": namespace,
        "objects": objects,
    }))
}
