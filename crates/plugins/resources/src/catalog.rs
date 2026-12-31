//! The resource catalog (spec 030 / H09): reads of live resources, environments and releases for
//! the platform's own work (the configuration resolver, the drift check), through the
//! `ResourceCatalog` slot of `ever_one_resources_api`. It checks no permission: its callers act
//! for the platform or check the person's permission first.

use async_trait::async_trait;
use ever_one_core::{AccessScope, OneError, WorkspaceId};
use ever_one_resources_api::deploy::EnvironmentDeploy;
use ever_one_resources_api::model::EnvironmentKind;
use ever_one_resources_api::slots::{
    CatalogReader, CatalogScope, EnvironmentInfo, ReleaseInfo, ResourceInfo, ScopeOf,
};
use sqlx::Row;

use crate::Deps;
use crate::store::{self, ResourceFilter, pg};

/// The most resources one listing returns.
const LIMIT: i64 = 5_000;

/// The plugin's [`CatalogReader`].
pub(crate) struct Catalog(pub(crate) Deps);

fn resource_info(
    workspace: WorkspaceId,
    r: store::Resource,
    env_kind: EnvironmentKind,
) -> ResourceInfo {
    ResourceInfo {
        id: r.id,
        workspace,
        project_id: r.project_id,
        environment_id: r.environment_id,
        environment_name: r.environment,
        environment_kind: env_kind,
        name: r.name,
        kind: r.kind,
        spec: r.spec,
        current_release_id: r.current_release_id,
        ref_key: r.ref_key,
        untrusted: r.untrusted,
    }
}

fn environment_info(workspace: WorkspaceId, e: store::Environment) -> EnvironmentInfo {
    EnvironmentInfo {
        kind: EnvironmentKind::parse(&e.kind).unwrap_or_else(|| EnvironmentKind::of_name(&e.name)),
        deploy: EnvironmentDeploy::of(&e.settings),
        protected: e.protected,
        id: e.id,
        workspace,
        project_id: e.project_id,
        name: e.name,
    }
}

impl Catalog {
    async fn with_kind(
        &self,
        workspace: WorkspaceId,
        r: store::Resource,
    ) -> Result<ResourceInfo, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        let kind = store::environment_by_id(&mut conn, workspace, &r.environment_id)
            .await?
            .and_then(|e| EnvironmentKind::parse(&e.kind))
            .unwrap_or_else(|| EnvironmentKind::of_name(&r.environment));
        Ok(resource_info(workspace, r, kind))
    }

    /// Decision 15 (`shared`): the template resource named `name` that the preview of
    /// `ref_key` in the preview environment `environment_id` shares. Only a live base
    /// resource of the same project, in an environment that is neither production nor
    /// protected, is ever answered, whatever the `previews` plugin says.
    async fn shared_named(
        &self,
        workspace: WorkspaceId,
        environment_id: &str,
        name: &str,
        ref_key: &str,
    ) -> Result<Option<store::Resource>, OneError> {
        let project_id = {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            match store::environment_by_id(&mut conn, workspace, environment_id).await? {
                Some(env) => env.project_id,
                None => return Ok(None),
            }
        };
        let shared = self
            .0
            .preview_shares
            .shared(workspace, &project_id, ref_key)
            .await?;
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        for id in shared {
            let Some(r) = store::resource_by_id(&mut conn, workspace, &id, false).await? else {
                continue;
            };
            if r.deleted_at.is_some()
                || r.is_instance()
                || r.name != name
                || r.project_id != project_id
                || r.environment_id == environment_id
            {
                continue;
            }
            let Some(env) =
                store::environment_by_id(&mut conn, workspace, &r.environment_id).await?
            else {
                continue;
            };
            let kind = EnvironmentKind::parse(&env.kind)
                .unwrap_or_else(|| EnvironmentKind::of_name(&env.name));
            if env.protected || kind == EnvironmentKind::Production {
                continue;
            }
            return Ok(Some(r));
        }
        Ok(None)
    }
}

#[async_trait]
impl CatalogReader for Catalog {
    async fn resource(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ResourceInfo>, OneError> {
        let found = {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            store::resource_by_id(&mut conn, workspace, id, false).await?
        };
        match found.filter(|r| r.deleted_at.is_none()) {
            Some(r) => Ok(Some(self.with_kind(workspace, r).await?)),
            None => Ok(None),
        }
    }

    async fn resource_named_at(
        &self,
        workspace: WorkspaceId,
        environment_id: &str,
        name: &str,
        ref_key: &str,
    ) -> Result<Option<ResourceInfo>, OneError> {
        // Decision 5: the same-ref sibling, else the base resource, else (decision 15) a
        // template resource the preview shares.
        let found = {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            match store::resource_by_name_at(&mut conn, workspace, environment_id, name, ref_key)
                .await?
            {
                Some(r) => Some(r),
                None if !ref_key.is_empty() => {
                    store::resource_by_name(&mut conn, workspace, environment_id, name).await?
                }
                None => None,
            }
        };
        let found = match found {
            None if !ref_key.is_empty() => {
                self.shared_named(workspace, environment_id, name, ref_key)
                    .await?
            }
            found => found,
        };
        match found {
            Some(r) => Ok(Some(self.with_kind(workspace, r).await?)),
            None => Ok(None),
        }
    }

    async fn resource_named(
        &self,
        workspace: WorkspaceId,
        environment_id: &str,
        name: &str,
    ) -> Result<Option<ResourceInfo>, OneError> {
        let found = {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            store::resource_by_name(&mut conn, workspace, environment_id, name).await?
        };
        match found {
            Some(r) => Ok(Some(self.with_kind(workspace, r).await?)),
            None => Ok(None),
        }
    }

    async fn resources(
        &self,
        workspace: WorkspaceId,
        scope: CatalogScope,
    ) -> Result<Vec<ResourceInfo>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        let (project_id, environment_id) = match &scope {
            CatalogScope::Workspace => (None, None),
            CatalogScope::Project(p) => (Some(p.as_str()), None),
            CatalogScope::Environment(e) => (None, Some(e.as_str())),
        };
        let rows = store::resources(
            &mut conn,
            workspace,
            &ResourceFilter {
                project_id,
                environment_id,
                limit: LIMIT,
                ..ResourceFilter::default()
            },
        )
        .await?;
        // One read of the environments' kinds for the whole listing.
        let kinds: std::collections::BTreeMap<String, String> = sqlx::query(
            "SELECT id, kind FROM p_resources.environments WHERE workspace_id = $1 AND id = ANY($2)",
        )
        .bind(workspace.to_string())
        .bind(
            rows.iter()
                .map(|r| r.environment_id.clone())
                .collect::<Vec<_>>(),
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(pg)?
        .iter()
        .map(|r| Ok((r.try_get("id").map_err(pg)?, r.try_get("kind").map_err(pg)?)))
        .collect::<Result<_, OneError>>()?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let kind = kinds
                    .get(&r.environment_id)
                    .and_then(|k| EnvironmentKind::parse(k))
                    .unwrap_or_else(|| EnvironmentKind::of_name(&r.environment));
                resource_info(workspace, r, kind)
            })
            .collect())
    }

    async fn environment(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<EnvironmentInfo>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        Ok(store::environment_by_id(&mut conn, workspace, id)
            .await?
            .map(|e| environment_info(workspace, e)))
    }

    async fn environment_named(
        &self,
        workspace: WorkspaceId,
        project_id: &str,
        name: &str,
    ) -> Result<Option<EnvironmentInfo>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        Ok(
            store::environment_by_name(&mut conn, workspace, project_id, name)
                .await?
                .map(|e| environment_info(workspace, e)),
        )
    }

    async fn release(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ReleaseInfo>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        let row = sqlx::query(
            "SELECT id, resource_id, workload, workload_hash, config_hash,
                    source->>'commit' AS commit_sha,source->>'package' AS package,
                    source->'private_app' AS private_app,source->>'deployment_id' AS deployment_id
               FROM p_resources.releases WHERE workspace_id = $1 AND id = $2",
        )
        .bind(workspace.to_string())
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
        row.map(|r| {
            let workload: serde_json::Value = r.try_get("workload").map_err(pg)?;
            Ok(ReleaseInfo {
                package: r.try_get("package").map_err(pg)?,
                deployment_id: r.try_get("deployment_id").map_err(pg)?,
                private_app: r
                    .try_get::<Option<serde_json::Value>, _>("private_app")
                    .map_err(pg)?
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(OneError::internal)?,
                id: r.try_get("id").map_err(pg)?,
                resource_id: r.try_get("resource_id").map_err(pg)?,
                workload: serde_json::from_value(workload).map_err(OneError::internal)?,
                workload_hash: r.try_get("workload_hash").map_err(pg)?,
                config_hash: r.try_get("config_hash").map_err(pg)?,
                commit: r.try_get("commit_sha").map_err(pg)?,
            })
        })
        .transpose()
    }

    async fn access_scope(
        &self,
        workspace: WorkspaceId,
        object: ScopeOf<'_>,
    ) -> Result<Option<AccessScope>, OneError> {
        let deps = &self.0;
        let found = match object {
            ScopeOf::Project(id) => crate::scope::project_by_id(deps, workspace, id)
                .await
                .map(|p| crate::scope::of_project(&p)),
            ScopeOf::Environment(id) => crate::scope::environment(deps, workspace, id).await,
            ScopeOf::EnvironmentNamed { project_id, name } => {
                crate::scope::named_environment(deps, workspace, project_id, name).await
            }
            ScopeOf::Resource(id) => crate::scope::resource(deps, workspace, id).await,
        };
        match found {
            Ok(scope) => Ok(Some(scope)),
            Err(OneError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }
}
