//! Spec 044 / H23: the access scope of this plugin's objects, which role bindings are checked
//! against (decision 9). A deployment of a resource is the resource's; any other deployment is its
//! project's environment, by name. The `resources` plugin answers both (`ResourceCatalog`), so a
//! condition on labels, a kind or an environment reads the same here as there.
//!
//! No pooled connection is held across the catalog or the project directory (they take their
//! own).

use std::collections::HashMap;

use ever_one_core::{AccessScope, OneError, WorkspaceId};
use ever_one_resources_api::slots::ScopeOf;
use ever_one_tenancy::ScopeFilter;

use crate::Deps;
use crate::store::{self, Deployment, pg};

/// The environment a deployment goes to when none is named.
const PRODUCTION: &str = "production";

async fn of(
    deps: &Deps,
    workspace: WorkspaceId,
    object: ScopeOf<'_>,
    what: &str,
) -> Result<AccessScope, OneError> {
    deps.catalog
        .access_scope(workspace, object)
        .await?
        .ok_or_else(|| OneError::not_found(what))
}

/// The environment `env` (production when none) of the project `slug` names.
pub(crate) async fn environment(
    deps: &Deps,
    workspace: WorkspaceId,
    slug: &str,
    env: Option<&str>,
) -> Result<AccessScope, OneError> {
    let project = deps.projects.resolve(workspace, slug).await?;
    of(
        deps,
        workspace,
        ScopeOf::EnvironmentNamed {
            project_id: &project.id,
            name: env.unwrap_or(PRODUCTION),
        },
        "project",
    )
    .await
}

/// The environment `id` names (a group deploy of an environment).
pub(crate) async fn environment_by_id(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    of(deps, workspace, ScopeOf::Environment(id), "environment").await
}

/// The resource `id` names.
pub(crate) async fn resource(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    of(deps, workspace, ScopeOf::Resource(id), "resource").await
}

/// A deployment's scope: its resource's, or its project's environment.
pub(crate) async fn of_deployment(
    deps: &Deps,
    workspace: WorkspaceId,
    d: &Deployment,
) -> Result<AccessScope, OneError> {
    let object = match &d.resource_id {
        Some(resource) => ScopeOf::Resource(resource),
        None => ScopeOf::EnvironmentNamed {
            project_id: &d.project_id,
            name: &d.env,
        },
    };
    of(deps, workspace, object, "deployment").await
}

/// The deployment `id` names, read in `workspace` only.
pub(crate) async fn deployment(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    let d = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        store::get(&mut conn, workspace, id).await?
    };
    of_deployment(deps, workspace, &d).await
}

/// The production environment of the project of the deployment `id` names: what a promotion
/// changes.
pub(crate) async fn promotion(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    let d = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        store::get(&mut conn, workspace, id).await?
    };
    of(
        deps,
        workspace,
        ScopeOf::EnvironmentNamed {
            project_id: &d.project_id,
            name: PRODUCTION,
        },
        "deployment",
    )
    .await
}

/// What `filter` lets through of rows read by a list (decision 9), in memory: one catalog read
/// per resource or environment the rows name. A `limit` applies before the filter, so a filtered
/// page can be shorter (as for the resources plugin's lists).
pub(crate) struct Visible {
    filter: ScopeFilter,
    seen: HashMap<(Option<String>, String, String), bool>,
}

impl Visible {
    /// The filter for `permission`.
    ///
    /// # Errors
    /// Storage failures.
    pub(crate) async fn of(
        deps: &Deps,
        principal: &ever_one_core::Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> Result<Self, OneError> {
        Ok(Self {
            filter: deps
                .tenancy
                .visible(principal, workspace, permission)
                .await?,
            seen: HashMap::new(),
        })
    }

    /// Whether anything of the project `project_id` can pass (a list of one project answers not
    /// found when nothing can, decision 10).
    pub(crate) fn touches(&self, project_id: &str) -> bool {
        match &self.filter {
            ScopeFilter::All => true,
            ScopeFilter::Only(reaches) => reaches.iter().any(|r| r.touches(project_id)),
        }
    }

    /// Whether the object a deployment lives in passes: its resource, or its project's
    /// environment `env`.
    ///
    /// # Errors
    /// The catalog's.
    pub(crate) async fn passes(
        &mut self,
        deps: &Deps,
        workspace: WorkspaceId,
        resource: Option<&str>,
        project_id: &str,
        env: &str,
    ) -> Result<bool, OneError> {
        if matches!(self.filter, ScopeFilter::All) {
            return Ok(true);
        }
        let key = (
            resource.map(str::to_owned),
            project_id.to_owned(),
            env.to_owned(),
        );
        if let Some(seen) = self.seen.get(&key) {
            return Ok(*seen);
        }
        let object = match resource {
            Some(resource) => ScopeOf::Resource(resource),
            None => ScopeOf::EnvironmentNamed {
                project_id,
                name: env,
            },
        };
        let passes = match deps.catalog.access_scope(workspace, object).await? {
            Some(scope) => self.filter.matches(&scope),
            None => false,
        };
        self.seen.insert(key, passes);
        Ok(passes)
    }
}
