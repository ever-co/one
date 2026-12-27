//! Encrypted volumes' keys (spec 034 / H13 decision 19).
//!
//! A volume's key is made on its first lease: 512 random bits, sealed with the installation's key
//! ring into `p_volumes.volumes.key_sealed` with the associated data
//! `volumes:<resource_id>:<key_version>` (the column `ever-one reseal` knows), so a sealed key
//! opens only for its own volume and version. It is never stored in the clear, and leaves One
//! only as the answer to the node that holds the volume (`target-node`'s `secret.value`), which
//! keeps it in memory.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_deploy_api::volume_target::{KeyRotation, VolumeKeyStore};
use sqlx::PgPool;

/// The key store over `p_volumes.volumes`.
pub(crate) struct KeyStore {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Arc<Sealer>,
}

fn aad(resource: &str, version: i32) -> String {
    format!("volumes:{resource}:{version}")
}

fn storage(e: impl std::fmt::Display) -> OneError {
    OneError::internal(format!("volume keys: {e}"))
}

impl KeyStore {
    /// The sealed key of `resource` in `workspace` and its version, if it has one.
    async fn sealed(
        &self,
        workspace: &str,
        resource: &str,
    ) -> Result<Option<(String, i32)>, OneError> {
        let row: Option<(Option<String>, i32)> = sqlx::query_as(
            "SELECT key_sealed, key_version FROM p_volumes.volumes \
             WHERE resource_id = $1 AND workspace_id = $2",
        )
        .bind(resource)
        .bind(workspace)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        Ok(row.and_then(|(sealed, version)| sealed.map(|s| (s, version))))
    }

    /// The current key's version, and a rotation's next key with its version, of `resource`.
    async fn versions(
        &self,
        workspace: &str,
        resource: &str,
    ) -> Result<Option<Versions>, OneError> {
        let row: Option<KeyRow> = sqlx::query_as(
            "SELECT key_sealed, key_version, key_next_sealed, key_next_version \
             FROM p_volumes.volumes WHERE resource_id = $1 AND workspace_id = $2",
        )
        .bind(resource)
        .bind(workspace)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        Ok(row.and_then(|(current, version, next, next_version)| {
            Some(Versions {
                current: current?,
                version,
                next: next.zip(next_version),
            })
        }))
    }
}

/// A volume's key columns: the current key and its version, a rotation's next key and its.
type KeyRow = (Option<String>, i32, Option<String>, Option<i32>);

/// A volume's sealed keys: the current one and its version, and a rotation's next one.
struct Versions {
    current: String,
    version: i32,
    next: Option<(String, i32)>,
}

fn version_u32(v: i32) -> u32 {
    u32::try_from(v).unwrap_or(0)
}

#[async_trait]
impl VolumeKeyStore for KeyStore {
    async fn lease(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        size_gib: u32,
    ) -> Result<String, OneError> {
        let workspace = workspace.to_string();
        if let Some((sealed, version)) = self.sealed(&workspace, resource).await? {
            return self
                .sealer
                .open_str(&sealed, &aad(resource, version))
                .map_err(storage);
        }
        // The first lease makes the key. Two at once: the first sealed one stays, and both
        // answer it (read back below).
        let key = ever_one_crypto::random_key().map_err(storage)?;
        let sealed = self
            .sealer
            .seal_str(&key, &aad(resource, 1))
            .map_err(storage)?;
        sqlx::query(
            "INSERT INTO p_volumes.volumes \
                 (resource_id, workspace_id, driver, size_gib, encrypted, key_sealed, key_version) \
             VALUES ($1, $2, 'image', $3, true, $4, 1) \
             ON CONFLICT (resource_id) DO UPDATE \
                 SET encrypted = true, \
                     key_sealed = COALESCE(p_volumes.volumes.key_sealed, EXCLUDED.key_sealed), \
                     key_version = CASE WHEN p_volumes.volumes.key_sealed IS NULL \
                                        THEN 1 ELSE p_volumes.volumes.key_version END, \
                     updated_at = now() \
             WHERE p_volumes.volumes.workspace_id = EXCLUDED.workspace_id",
        )
        .bind(resource)
        .bind(&workspace)
        .bind(i32::try_from(size_gib.clamp(1, 16_384)).unwrap_or(1))
        .bind(&sealed)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        let (sealed, version) = self
            .sealed(&workspace, resource)
            .await?
            .ok_or_else(|| OneError::not_found("volume key"))?;
        self.sealer
            .open_str(&sealed, &aad(resource, version))
            .map_err(storage)
    }

    async fn lease_version(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        version: u32,
    ) -> Result<Option<String>, OneError> {
        let Some(keys) = self.versions(&workspace.to_string(), resource).await? else {
            return Ok(None);
        };
        let sealed = if version_u32(keys.version) == version {
            Some((keys.current, keys.version))
        } else {
            keys.next.filter(|(_, v)| version_u32(*v) == version)
        };
        sealed
            .map(|(sealed, v)| {
                self.sealer
                    .open_str(&sealed, &aad(resource, v))
                    .map_err(storage)
            })
            .transpose()
    }

    async fn rotation(
        &self,
        workspace: WorkspaceId,
        resource: &str,
    ) -> Result<Option<KeyRotation>, OneError> {
        Ok(self
            .versions(&workspace.to_string(), resource)
            .await?
            .and_then(|keys| {
                keys.next.map(|(_, next)| KeyRotation {
                    from_version: version_u32(keys.version),
                    to_version: version_u32(next),
                })
            }))
    }

    async fn begin_rotation(
        &self,
        workspace: WorkspaceId,
        resource: &str,
    ) -> Result<KeyRotation, OneError> {
        let workspace = workspace.to_string();
        let keys = self
            .versions(&workspace, resource)
            .await?
            .ok_or_else(|| OneError::not_found("volume key"))?;
        if let Some((_, next)) = keys.next {
            return Ok(KeyRotation {
                from_version: version_u32(keys.version),
                to_version: version_u32(next),
            });
        }
        let next = keys.version + 1;
        let key = ever_one_crypto::random_key().map_err(storage)?;
        let sealed = self
            .sealer
            .seal_str(&key, &aad(resource, next))
            .map_err(storage)?;
        // Only where no rotation is under way: two at once keep the first next key.
        sqlx::query(
            "UPDATE p_volumes.volumes SET key_next_sealed = $3, key_next_version = $4, \
                 updated_at = now() \
             WHERE resource_id = $1 AND workspace_id = $2 AND key_next_sealed IS NULL \
               AND key_version = $5",
        )
        .bind(resource)
        .bind(&workspace)
        .bind(&sealed)
        .bind(next)
        .bind(keys.version)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        let keys = self
            .versions(&workspace, resource)
            .await?
            .ok_or_else(|| OneError::not_found("volume key"))?;
        let (_, to) = keys.next.ok_or_else(|| {
            OneError::Conflict("volume-key: the rotation changed meanwhile".into())
        })?;
        Ok(KeyRotation {
            from_version: version_u32(keys.version),
            to_version: version_u32(to),
        })
    }

    async fn end_rotation(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        to_version: u32,
    ) -> Result<(), OneError> {
        let workspace = workspace.to_string();
        let keys = self
            .versions(&workspace, resource)
            .await?
            .ok_or_else(|| OneError::not_found("volume key"))?;
        if version_u32(keys.version) == to_version && keys.next.is_none() {
            return Ok(());
        }
        if keys.next.as_ref().map(|(_, v)| version_u32(*v)) != Some(to_version) {
            return Err(OneError::Conflict(format!(
                "volume-key: no rotation to version {to_version} is under way"
            )));
        }
        let to = i32::try_from(to_version).unwrap_or(i32::MAX);
        let mut tx = self.pool.begin().await.map_err(storage)?;
        sqlx::query(
            "UPDATE p_volumes.volumes SET key_sealed = key_next_sealed, \
                 key_version = key_next_version, key_next_sealed = NULL, \
                 key_next_version = NULL, updated_at = now() \
             WHERE resource_id = $1 AND workspace_id = $2 AND key_next_version = $3",
        )
        .bind(resource)
        .bind(&workspace)
        .bind(to)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        // The volume's snapshots on its node were rekeyed with it (a copy's key
        // slot, an archive's age layer): they open with the new version's key now, as the
        // volume does.
        sqlx::query(
            "UPDATE p_volumes.snapshots SET key_version = $2 \
             WHERE volume_id = $1 AND key_version = $3 \
               AND (kind = 'native' OR (kind = 'archive' AND location = 'node'))",
        )
        .bind(resource)
        .bind(to)
        .bind(keys.version)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        Ok(())
    }
}
