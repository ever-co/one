//! Spec 044 / H23: the access scope of this plugin's objects that belong to a resource (its source
//! check, its webhook, its uploads), which role bindings are checked against (decision 9). The
//! resources plugin answers the resource's scope (`ResourceCatalog`), so a condition reads the
//! same here as there. Connections and what they browse (repositories, branches, tags, trees) are
//! the workspace's and stay with the role.

use ever_one_core::{AccessScope, OneError, WorkspaceId};
use ever_one_resources_api::slots::ScopeOf;
use sqlx::Row;

use crate::Deps;

/// The resource `id` names.
pub(crate) async fn resource(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    deps.catalog
        .access_scope(workspace, ScopeOf::Resource(id))
        .await?
        .ok_or_else(|| OneError::not_found("resource"))
}

/// The upload `id` names: its resource's scope.
pub(crate) async fn upload(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    let resource_id: String = sqlx::query(
        "SELECT resource_id FROM p_sources.uploads WHERE id = $1 AND workspace_id = $2",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(|e| OneError::Upstream {
        service: "postgres".into(),
        message: e.to_string(),
    })?
    .ok_or_else(|| OneError::not_found("upload"))?
    .get("resource_id");
    resource(deps, workspace, &resource_id).await
}
