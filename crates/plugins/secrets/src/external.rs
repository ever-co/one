//! Keys of bound secret managers (spec 030 / H09 decisions 19 and 22): what a reference pins
//! when a configuration is resolved, how its value is read where it is delivered, and the poll
//! that notices a new version.
//!
//! A pinned key is a [`SecretAddress`] whose backend is `ext:<binding id>` and whose address is
//! `<path>#<key>`. Its version is the last one **seen**: asked from the manager the first time a
//! key is resolved, then kept current by the `secrets.external_poll` schedule (every 15 minutes),
//! so resolving a configuration (a release, a drift check) does not call the manager again. The
//! value itself is never stored: it is read from the manager at delivery, at the pinned version.

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload::SecretAddress;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_resources_api::slots::ResourceInfo;
use ever_one_secrets_api::{SecretValue, SecretsError};
use serde_json::{Value, json};
use sqlx::Row;

use crate::Deps;
use crate::bindings::{self, Binding};
use crate::vars::pg;

/// The poll's job kind.
pub(crate) const POLL_JOB: &str = "secrets.external_poll";

/// How many keys one poll asks about (the next one takes the rest, oldest check first).
const POLL_BATCH: i64 = 500;

/// The backend a pinned address names for a key of binding `id`.
fn backend_of(id: &str) -> String {
    format!("ext:{id}")
}

/// Whether a pinned address is a key of a bound manager; its binding id.
pub(crate) fn binding_of(address: &SecretAddress) -> Option<&str> {
    address.backend.strip_prefix("ext:")
}

fn refused(reference: &str, e: SecretsError) -> Result<String, OneError> {
    match e {
        SecretsError::TokenUnavailable(why)
        | SecretsError::Unsupported(why)
        | SecretsError::Other(OneError::NotFound(why) | OneError::Invalid(why)) => {
            Ok(format!("`{reference}`: {why}"))
        }
        // The manager did not answer: the configuration cannot be resolved now. A problem, not
        // an error, so a drift check of an unreachable manager does not hold its consumer.
        SecretsError::Other(OneError::Upstream { .. }) => {
            Ok(format!("`{reference}`: the secret manager did not answer"))
        }
        SecretsError::Other(e) => Err(e),
    }
}

async fn seen(
    deps: &Deps,
    binding: &str,
    path: &str,
    key: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar(
        "SELECT version FROM p_secrets.external_versions
          WHERE binding_id = $1 AND path = $2 AND key = $3",
    )
    .bind(binding)
    .bind(path)
    .bind(key)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)
}

async fn remember(
    deps: &Deps,
    binding: &str,
    path: &str,
    key: &str,
    version: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_secrets.external_versions (binding_id, path, key, version, checked_at)
         VALUES ($1, $2, $3, $4, now())
         ON CONFLICT (binding_id, path, key)
         DO UPDATE SET version = EXCLUDED.version, checked_at = now()",
    )
    .bind(binding)
    .bind(path)
    .bind(key)
    .bind(version)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// What `ext:<label>/<path>#<key>` pins for `resource`, or why it cannot be used there: the
/// binding must exist in the workspace and be assigned to the resource's project and
/// environment.
///
/// # Errors
/// Storage failures (a refusal is the inner `Err`).
pub(crate) async fn pin(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &ResourceInfo,
    label: &str,
    path: &str,
    key: &str,
) -> Result<Result<SecretAddress, String>, OneError> {
    let reference = format!("ext:{label}/{path}#{key}");
    let found = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        bindings::find(&mut conn, workspace, label, false).await?
    };
    let Some(binding) = found else {
        return Ok(Err(format!(
            "`{reference}`: no secret manager is bound as `{label}`"
        )));
    };
    if !binding.allows(&resource.project_id, &resource.environment_id) {
        // Decision 19: keys resolve only for resources of an assigned project and environment.
        return Ok(Err(format!(
            "`{reference}`: `{label}` is not assigned to this project and environment"
        )));
    }
    let Some(manager) = deps.externals.get(&binding.backend) else {
        return Ok(Err(format!(
            "`{reference}`: the `{}` manager is not available on this installation",
            binding.backend
        )));
    };
    let version = if let Some(version) = seen(deps, &binding.id, path, key).await? {
        version
    } else {
        let external = binding.external(deps)?;
        match manager.resolve_ref(&external, path, key, None).await {
            Ok(value) => {
                remember(deps, &binding.id, path, key, &value.version).await?;
                value.version
            }
            Err(e) => return refused(&reference, e).map(Err),
        }
    };
    Ok(Ok(SecretAddress {
        backend: backend_of(&binding.id),
        address: format!("{path}#{key}"),
        version: Some(version),
    }))
}

/// The value of a pinned key, read from its manager now, and whether the pinned version was gone
/// so that the current one stands in (decision 20).
///
/// # Errors
/// [`OneError::NotFound`] when the binding was removed; the manager's refusal.
pub(crate) async fn fetch(
    deps: &Deps,
    workspace: WorkspaceId,
    binding_id: &str,
    address: &SecretAddress,
) -> Result<(SecretValue, bool), OneError> {
    let binding: Option<Binding> = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        bindings::find(&mut conn, workspace, binding_id, false).await?
    }
    // By id only: a label that reads like an id never stands for one.
    .filter(|b| b.id == binding_id);
    let Some(binding) = binding else {
        return Err(OneError::not_found(
            "the secret manager this value was bound through is no longer bound",
        ));
    };
    let (path, key) = address
        .address
        .rsplit_once('#')
        .ok_or_else(|| OneError::invalid("a malformed secret address"))?;
    let manager = deps.externals.get(&binding.backend).ok_or_else(|| {
        OneError::NotConfigured(format!(
            "the `{}` manager is not available on this installation",
            binding.backend
        ))
    })?;
    let external = binding.external(deps)?;
    if let Some(version) = &address.version {
        match manager
            .resolve_ref(&external, path, key, Some(version))
            .await
        {
            Ok(value) => return Ok((value.value, false)),
            // The pinned version is gone from the manager: the current one, and say so.
            Err(SecretsError::Other(OneError::NotFound(_))) => {}
            Err(e) => return Err(bindings::external_error(e)),
        }
    }
    let current = manager
        .resolve_ref(&external, path, key, None)
        .await
        .map_err(bindings::external_error)?;
    Ok((current.value, address.version.is_some()))
}

/// The poll.
pub(crate) struct Poll(pub(crate) Deps);

#[async_trait]
impl JobHandler for Poll {
    fn kind(&self) -> &'static str {
        POLL_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match poll(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// Asks each referenced key's manager for its current version (claim, call, write: no
/// transaction spans a call) and publishes one `variables.changed` per workspace where a
/// version moved, so the drift check runs at once; how many versions moved.
pub(crate) async fn poll(deps: &Deps) -> Result<usize, OneError> {
    let rows = sqlx::query(
        "SELECT v.binding_id, v.path, v.key, v.version, b.workspace_id
           FROM p_secrets.external_versions v
           JOIN p_secrets.bindings b ON b.id = v.binding_id AND b.deleted_at IS NULL
          ORDER BY v.checked_at
          LIMIT $1",
    )
    .bind(POLL_BATCH)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut moved = 0;
    let mut changed: BTreeSet<WorkspaceId> = BTreeSet::new();
    for row in rows {
        let binding_id: String = row.try_get("binding_id").map_err(pg)?;
        let path: String = row.try_get("path").map_err(pg)?;
        let key: String = row.try_get("key").map_err(pg)?;
        let version: String = row.try_get("version").map_err(pg)?;
        let workspace: String = row.try_get("workspace_id").map_err(pg)?;
        let Ok(workspace) = workspace.parse::<WorkspaceId>() else {
            continue;
        };
        let binding = {
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            bindings::find(&mut conn, workspace, &binding_id, false).await?
        }
        .filter(|b| b.id == binding_id);
        let now = match &binding {
            None => None,
            Some(b) => match deps.externals.get(&b.backend) {
                None => None,
                Some(manager) => manager
                    .resolve_ref(&b.external(deps)?, &path, &key, None)
                    .await
                    .ok()
                    .map(|v| v.version),
            },
        };
        // A manager that did not answer keeps the version last seen; the next poll asks again.
        let next = now.as_deref().unwrap_or(&version);
        remember(deps, &binding_id, &path, &key, next).await?;
        if next != version {
            moved += 1;
            changed.insert(workspace);
        }
    }
    for workspace in changed {
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                ever_one_secrets_api::config::topic(workspace),
                ever_one_secrets_api::config::VARIABLES_CHANGED,
                json!({ "ids": [], "names": [], "scope": "workspace", "change": "external" }),
            ),
        )
        .await
        .map_err(OneError::from)?;
        crate::vars::bump_generation(&mut tx, workspace).await?;
        tx.commit().await.map_err(pg)?;
    }
    Ok(moved)
}
