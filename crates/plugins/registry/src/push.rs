//! Where a resource's images go (decision 26), behind the
//! [`PushTargets`](ever_one_image_registry_api::PushTargets) slot: the workspace's default push
//! registry, else the built-in one; the repository is recorded as One's (retention's scope).
//! Whether images are still kept (retention marks what it deleted), and mirroring an image into
//! a resource's repository (decision 30), go through the same slot.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_image_registry_api::{
    Capabilities, CopySource, ImageRegistry, PushTarget, PushTargetResolver, Reference,
    repository_for,
};
use sqlx::Row as _;

use crate::Deps;
use crate::store::{self, pg};

/// How long the grants a mirror copies with live.
const GRANT_TTL: std::time::Duration = std::time::Duration::from_mins(5);

/// The resolver the plugin installs.
pub(crate) struct Resolver(pub(crate) Deps);

/// The reader the plugin installs: a workspace's registry, opened with its credential, for image
/// sources to read (spec 029 / H08 decision 23).
pub(crate) struct Reader(pub(crate) Deps);

#[async_trait]
impl ever_one_image_registry_api::RegistryReader for Reader {
    async fn open(
        &self,
        workspace: WorkspaceId,
        registry: &str,
    ) -> Result<std::sync::Arc<dyn ever_one_image_registry_api::ImageRegistry>, OneError> {
        let config = store::config(&self.0.pool, &self.0.sealer, workspace, registry).await?;
        self.0.registries.open(&config).map_err(OneError::from)
    }

    async fn open_by_host(
        &self,
        workspace: WorkspaceId,
        host: &str,
    ) -> Result<Option<std::sync::Arc<dyn ever_one_image_registry_api::ImageRegistry>>, OneError>
    {
        Ok(by_host(&self.0, workspace, host)
            .await?
            .map(|(_, registry)| registry))
    }

    async fn has_host(&self, workspace: WorkspaceId, host: &str) -> Result<bool, OneError> {
        Ok(id_by_host(&self.0, workspace, host).await?.is_some())
    }
}

/// The id of the registry [`by_host`] opens, read from its row alone: no credential is unsealed
/// (a deploy flow's plan asks only whether there is one).
///
/// # Errors
/// Storage failures.
async fn id_by_host(
    deps: &Deps,
    workspace: WorkspaceId,
    host: &str,
) -> Result<Option<String>, OneError> {
    // Endpoints are kept normalised (`check_endpoint`): the host is compared the same way.
    let Ok(host) = ever_one_image_registry_api::reference::normalise_endpoint(host) else {
        return Ok(None);
    };
    sqlx::query_scalar(
        "SELECT id FROM p_registry.registries
          WHERE deleted_at IS NULL AND endpoint = $1
            AND (workspace_id = $2 OR workspace_id IS NULL)
          ORDER BY workspace_id IS NULL, created_at
          LIMIT 1",
    )
    .bind(&host)
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)
}

/// The registry of `workspace` (its own first, else the built-in one) at `host`, with its row's
/// id, opened with its credential; `None` where the workspace has none there.
///
/// # Errors
/// Storage failures; a provider that cannot open the row.
pub(crate) async fn by_host(
    deps: &Deps,
    workspace: WorkspaceId,
    host: &str,
) -> Result<Option<(String, Arc<dyn ImageRegistry>)>, OneError> {
    let Some(id) = id_by_host(deps, workspace, host).await? else {
        return Ok(None);
    };
    let config = store::config(&deps.pool, &deps.sealer, workspace, &id).await?;
    let registry = deps.registries.open(&config).map_err(OneError::from)?;
    Ok(Some((id, registry)))
}

/// The registry `workspace` pushes to: its default push registry, else the installation's
/// built-in one. Its row's id and namespace, and the registry opened with its credential; `None`
/// where there is none. The opened registry stays in this plugin: `push_registry_info`
/// hands out only its endpoint and capabilities.
///
/// # Errors
/// Storage failures; a provider that cannot open the row.
async fn default_push(
    deps: &Deps,
    workspace: WorkspaceId,
) -> Result<Option<(String, Option<String>, Arc<dyn ImageRegistry>)>, OneError> {
    let Some(row) = sqlx::query(
        "SELECT id, namespace FROM p_registry.registries
          WHERE deleted_at IS NULL
            AND ((workspace_id = $1 AND default_push) OR workspace_id IS NULL)
          ORDER BY workspace_id IS NULL, created_at
          LIMIT 1",
    )
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    else {
        return Ok(None);
    };
    let registry_id: String = row.try_get("id").map_err(pg)?;
    let namespace: Option<String> = row.try_get("namespace").map_err(pg)?;
    let config = store::config(&deps.pool, &deps.sealer, workspace, &registry_id).await?;
    let registry = deps.registries.open(&config).map_err(OneError::from)?;
    Ok(Some((registry_id, namespace, registry)))
}

#[async_trait]
impl PushTargetResolver for Resolver {
    async fn push_target(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        resource_name: &str,
    ) -> Result<PushTarget, OneError> {
        let deps = &self.0;
        let (registry_id, namespace, registry) =
            default_push(deps, workspace).await?.ok_or_else(|| {
                OneError::NotConfigured(
                    "no-registry: this workspace has no default push registry and the \
                     installation has no built-in one; add a registry and make it the default"
                        .into(),
                )
            })?;
        let repository = repository_for(namespace.as_deref(), workspace, resource_name);
        sqlx::query(
            "INSERT INTO p_registry.repositories (registry_id, name, workspace_id, resource_id)
             VALUES ($1, $2, $3, $4) ON CONFLICT (registry_id, name) DO NOTHING",
        )
        .bind(&registry_id)
        .bind(&repository)
        .bind(workspace.to_string())
        .bind(resource_id)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
        Ok(PushTarget {
            registry_id,
            registry,
            repository,
        })
    }

    async fn push_registry_info(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<(String, Capabilities)>, OneError> {
        Ok(default_push(&self.0, workspace)
            .await?
            .map(|(_, _, registry)| (registry.endpoint().to_owned(), registry.capabilities())))
    }

    async fn retained(&self, workspace: WorkspaceId, images: &[String]) -> Result<bool, OneError> {
        if images.is_empty() {
            return Ok(true);
        }
        // `registry/repository@digest` against the images retention marked deleted.
        let gone: bool = sqlx::query_scalar(
            "SELECT EXISTS (
               SELECT 1 FROM p_registry.images i
                 JOIN p_registry.registries r ON r.id = i.registry_id
                 JOIN p_registry.repositories p
                   ON p.registry_id = i.registry_id AND p.name = i.repository
                WHERE p.workspace_id = $1 AND i.deleted_at IS NOT NULL
                  AND r.endpoint || '/' || i.repository || '@' || i.digest = ANY($2))",
        )
        .bind(workspace.to_string())
        .bind(images)
        .fetch_one(&self.0.pool)
        .await
        .map_err(pg)?;
        Ok(!gone)
    }

    async fn mirror(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        resource_name: &str,
        source: &Reference,
    ) -> Result<Reference, OneError> {
        let digest = source.digest().cloned().ok_or_else(|| {
            OneError::invalid(format!(
                "{}: an image is mirrored by digest; resolve it first",
                source.name()
            ))
        })?;
        let target = self
            .push_target(workspace, resource_id, resource_name)
            .await?;
        // A grant for the source where the workspace has a registry at its host; else the source
        // is read anonymously (a public image).
        let grant = match by_host(&self.0, workspace, source.registry()).await? {
            Some((_, upstream)) => Some(
                upstream
                    .pull_grant(source.repository(), GRANT_TTL)
                    .await
                    .map_err(OneError::from)?,
            ),
            None => None,
        };
        let push = target
            .registry
            .push_grant(&target.repository, GRANT_TTL)
            .await
            .map_err(OneError::from)?;
        let tag = format!("mirror-{}", digest.short(12));
        let copied = target
            .registry
            .copy(
                &CopySource {
                    reference: source.clone(),
                    grant,
                },
                &push,
                &target.repository,
                &[tag],
            )
            .await
            .map_err(OneError::from)?;
        sqlx::query(
            "INSERT INTO p_registry.images (registry_id, repository, digest)
             VALUES ($1, $2, $3)
             ON CONFLICT (registry_id, repository, digest)
             DO UPDATE SET deleted_at = NULL, pushed_at = now()",
        )
        .bind(&target.registry_id)
        .bind(&target.repository)
        .bind(copied.to_string())
        .execute(&self.0.pool)
        .await
        .map_err(pg)?;
        Reference::by_digest(target.registry.endpoint(), &target.repository, copied)
            .map_err(|e| OneError::invalid(e.to_string()))
    }
}
