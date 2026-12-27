//! Spec 044 / H23: the access scope of this plugin's objects, which role bindings are checked
//! against (decision 9), and the list filter.
//!
//! Every lookup reads in the caller's workspace only, so an id from another workspace is not
//! found. A pooled connection is never held across the project directory's call (it takes one of
//! its own).

use std::collections::BTreeMap;

use ever_one_core::{AccessScope, OneError, WorkspaceId};
use ever_one_project_registry_api::ProjectRef;
use ever_one_tenancy::ScopeFilter;
use serde_json::Value;

use crate::Deps;
use crate::store::{self, Environment, Resource};

fn labels(value: &Value) -> BTreeMap<String, String> {
    ever_one_resources_api::labels::from_json(value).unwrap_or_default()
}

/// A project's scope.
pub(crate) fn of_project(project: &ProjectRef) -> AccessScope {
    AccessScope {
        project: Some(project.id.clone()),
        project_slug: Some(project.slug.clone()),
        labels: project.labels.clone(),
        project_labels: project.labels.clone(),
        ..AccessScope::default()
    }
}

/// An environment's scope (its project's, plus its own).
pub(crate) fn of_environment(project: &ProjectRef, env: &Environment) -> AccessScope {
    AccessScope {
        environment: Some(env.id.clone()),
        labels: labels(&env.labels),
        env_kind: Some(env.kind.clone()),
        env_name: Some(env.name.clone()),
        env_protected: Some(env.protected),
        ..of_project(project)
    }
}

/// A resource's scope (its environment's, plus its own).
pub(crate) fn of_resource(
    project: &ProjectRef,
    env: &Environment,
    resource: &Resource,
) -> AccessScope {
    AccessScope {
        resource: Some(resource.id.clone()),
        kind: Some(resource.kind.clone()),
        labels: labels(&resource.labels),
        ..of_environment(project, env)
    }
}

/// The project `slug` names in `workspace`.
pub(crate) async fn project(
    deps: &Deps,
    workspace: WorkspaceId,
    slug: &str,
) -> Result<AccessScope, OneError> {
    Ok(of_project(&deps.projects.resolve(workspace, slug).await?))
}

/// A project by id, in `workspace` only.
pub(crate) async fn project_by_id(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<ProjectRef, OneError> {
    let project = deps.projects.by_id(id).await?;
    if project.workspace != workspace {
        return Err(OneError::not_found("project"));
    }
    Ok(project)
}

/// The environment `id` names in `workspace`, with its project.
pub(crate) async fn environment_of(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<(ProjectRef, Environment), OneError> {
    if !ever_one_resources_api::ids::is_id(id, ever_one_resources_api::ids::ENVIRONMENT) {
        return Err(OneError::not_found("environment"));
    }
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::environment_by_id(&mut conn, workspace, id)
            .await?
            .ok_or_else(|| OneError::not_found("environment"))?
    };
    let project = project_by_id(deps, workspace, &env.project_id).await?;
    Ok((project, env))
}

/// The environment `id` names, as a scope.
pub(crate) async fn environment(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    let (project, env) = environment_of(deps, workspace, id).await?;
    Ok(of_environment(&project, &env))
}

/// The scope of a resource about to be created in the environment `env` (a name) of project
/// `slug`: the environment's, with the new resource's kind and labels, so a binding's condition
/// on them applies to the create. The project's built-in environments are made first, as the
/// create itself makes them (`ops::project`): a new project may not have them yet.
pub(crate) async fn new_resource(
    deps: &Deps,
    workspace: WorkspaceId,
    slug: &str,
    env: &str,
    kind: Option<&str>,
    labels_in: Option<&Value>,
) -> Result<AccessScope, OneError> {
    let project = crate::ops::project(deps, workspace, slug).await?;
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::environment_by_name(&mut conn, workspace, &project.id, env)
            .await?
            .ok_or_else(|| OneError::not_found("environment"))?
    };
    Ok(AccessScope {
        kind: kind.map(str::to_owned),
        labels: labels_in.map(labels).unwrap_or_default(),
        ..of_environment(&project, &env)
    })
}

/// The environment `name` of the project `project_id`, as a scope (for other plugins' objects that
/// name an environment by name: a deployment, a domain). The project's built-in environments are
/// made first, as a write in them would; a name still not there is the project's scope with the
/// name, so a binding on the project, or a condition on `env.name`, still applies.
pub(crate) async fn named_environment(
    deps: &Deps,
    workspace: WorkspaceId,
    project_id: &str,
    name: &str,
) -> Result<AccessScope, OneError> {
    let project = project_by_id(deps, workspace, project_id).await?;
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::ensure_builtins(&mut conn, std::slice::from_ref(&project)).await?;
        store::environment_by_name(&mut conn, workspace, &project.id, name).await?
    };
    Ok(match env {
        Some(env) => of_environment(&project, &env),
        None => AccessScope {
            env_name: Some(name.to_owned()),
            ..of_project(&project)
        },
    })
}

/// The resource `id` names in `workspace` (deleted ones included: a restore names one), as a
/// scope.
pub(crate) async fn resource(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    if !ever_one_resources_api::ids::is_id(id, ever_one_resources_api::ids::RESOURCE) {
        return Err(OneError::not_found("resource"));
    }
    let (resource, env) = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let resource = store::resource_by_id(&mut conn, workspace, id, false)
            .await?
            .ok_or_else(|| OneError::not_found("resource"))?;
        let env = store::environment_by_id(&mut conn, workspace, &resource.environment_id)
            .await?
            .ok_or_else(|| OneError::not_found("resource"))?;
        (resource, env)
    };
    let project = project_by_id(deps, workspace, &resource.project_id).await?;
    Ok(of_resource(&project, &env, &resource))
}

/// The release `id` names in `workspace`: its resource's scope.
pub(crate) async fn release(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<AccessScope, OneError> {
    let resource_id = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        crate::releases::get(&mut conn, workspace, id)
            .await?
            .ok_or_else(|| OneError::not_found("release"))?
            .resource_id
    };
    resource(deps, workspace, &resource_id).await
}

/// What `permission` lets the principal see of one project's environments and resources,
/// applied in memory to the rows a list read (decision 9). A project's rows are few. A list that
/// spans a workspace would use the SQL form, `ScopeFilter::sql_clause`. A `limit` applies before
/// the filter, so a filtered page can be shorter than the limit.
pub(crate) struct Visible {
    filter: ScopeFilter,
    project: ProjectRef,
    /// The project's environments by id, read only when the filter is not everything.
    environments: BTreeMap<String, Environment>,
}

impl Visible {
    /// The filter for `permission` in the project `slug` names. Not found when nothing of the
    /// project is visible (decision 10: as if it did not exist).
    pub(crate) async fn of(
        deps: &Deps,
        principal: &ever_one_core::Principal,
        workspace: WorkspaceId,
        permission: &str,
        slug: &str,
    ) -> Result<Self, OneError> {
        let project = deps.projects.resolve(workspace, slug).await?;
        let filter = deps
            .tenancy
            .visible(principal, workspace, permission)
            .await?;
        let environments = match &filter {
            ScopeFilter::All => BTreeMap::new(),
            ScopeFilter::Only(reaches) => {
                if !reaches.iter().any(|r| r.touches(&project.id)) {
                    return Err(OneError::not_found("project"));
                }
                let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
                store::environments(&mut conn, workspace, &project.id)
                    .await?
                    .into_iter()
                    .map(|e| (e.id.clone(), e))
                    .collect()
            }
        };
        Ok(Self {
            filter,
            project,
            environments,
        })
    }

    /// Whether `env` passes.
    pub(crate) fn environment(&self, env: &Environment) -> bool {
        matches!(self.filter, ScopeFilter::All)
            || self.filter.matches(&of_environment(&self.project, env))
    }

    /// Whether `resource` passes.
    pub(crate) fn resource(&self, resource: &Resource) -> bool {
        if matches!(self.filter, ScopeFilter::All) {
            return true;
        }
        self.environments
            .get(&resource.environment_id)
            .is_some_and(|env| {
                self.filter
                    .matches(&of_resource(&self.project, env, resource))
            })
    }
}
