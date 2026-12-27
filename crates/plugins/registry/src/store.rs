//! `p_registry.registries`: a workspace's registries (and the built-in one every workspace sees),
//! with the credential's secret half sealed. Every write goes through the outbox and the audit
//! log in its own transaction.

use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_image_registry_api::reference::{check_repository, normalise_endpoint};
use ever_one_image_registry_api::{Credential, Flavour, RegistryConfig};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// Every column a view reads.
const COLUMNS: &str = "id, workspace_id, name, provider, flavour, endpoint, namespace, username, \
    credential_sealed, ca_bundle, default_push, allow_delete, created_by, created_at, updated_at";

/// The events a registry change announces, and their fields.
pub(crate) const EVENT_FIELDS: &[&str] = &[
    "id",
    "name",
    "provider",
    "flavour",
    "endpoint",
    "default_push",
];

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn ts(t: OffsetDateTime) -> Option<String> {
    t.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// The AAD a registry's secret is sealed under (declared for `ever-one reseal`).
pub(crate) fn aad(id: &str) -> String {
    format!("registry:registry:{id}")
}

/// The topic a workspace's registry events go to.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("registry:{workspace}")
}

/// A registry as every surface shows it: never the secret, only whether there is one.
pub(crate) fn view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let workspace: Option<String> = r.try_get("workspace_id")?;
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "name": r.try_get::<String, _>("name")?,
        "builtin": workspace.is_none(),
        "provider": r.try_get::<String, _>("provider")?,
        "flavour": r.try_get::<String, _>("flavour")?,
        "endpoint": r.try_get::<String, _>("endpoint")?,
        "namespace": r.try_get::<Option<String>, _>("namespace")?,
        "username": r.try_get::<Option<String>, _>("username")?,
        "has_credential": r.try_get::<Option<String>, _>("credential_sealed")?.is_some(),
        "has_ca_bundle": r.try_get::<Option<String>, _>("ca_bundle")?.is_some(),
        "default_push": r.try_get::<bool, _>("default_push")?,
        "allow_delete": r.try_get::<bool, _>("allow_delete")?,
        "created_by": r.try_get::<Option<String>, _>("created_by")?,
        "created_at": ts(r.try_get("created_at")?),
        "updated_at": ts(r.try_get("updated_at")?),
    }))
}

/// The workspace's registries and the built-in one, the default push registry first.
pub(crate) async fn list(pool: &PgPool, workspace: WorkspaceId) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_registry.registries \
         WHERE (workspace_id = $1 OR workspace_id IS NULL) AND deleted_at IS NULL \
         ORDER BY default_push DESC, workspace_id IS NULL, lower(name)"
    )))
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter().map(|r| view(r).map_err(pg)).collect()
}

/// One registry the workspace can see.
pub(crate) async fn get(
    pool: &PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Value, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_registry.registries \
         WHERE id = $1 AND (workspace_id = $2 OR workspace_id IS NULL) AND deleted_at IS NULL"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("registry {id}")))?;
    view(&row).map_err(pg)
}

/// What a create asks for, checked.
#[derive(Debug)]
pub(crate) struct NewRegistry {
    pub(crate) name: String,
    pub(crate) provider: String,
    pub(crate) flavour: Flavour,
    pub(crate) endpoint: String,
    pub(crate) namespace: Option<String>,
    pub(crate) credential: Option<Credential>,
    pub(crate) ca_bundle: Option<String>,
    pub(crate) default_push: bool,
    pub(crate) allow_delete: bool,
}

/// The built-in registry's repository prefix (`namespace` of the row with no workspace), if any.
///
/// # Errors
/// Storage failures.
pub(crate) async fn builtin_namespace(pool: &PgPool) -> Result<Option<String>, OneError> {
    let namespace: Option<Option<String>> = sqlx::query_scalar(
        "SELECT namespace FROM p_registry.registries
          WHERE workspace_id IS NULL AND deleted_at IS NULL
          ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(namespace.flatten())
}

/// The built-in registry's row id.
pub(crate) const BUILTIN_ID: &str = "reg_builtin";

/// Keeps the built-in registry's row (decision 27) at `endpoint`: no workspace, provider and
/// flavour `builtin`, created at the first boot that names the host, its endpoint kept current,
/// brought back if it was deleted. Installation configuration, not a person's change: no event,
/// no audit row.
///
/// # Errors
/// Storage failures.
pub(crate) async fn ensure_builtin(pool: &PgPool, endpoint: &str) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_registry.registries (id, workspace_id, name, provider, flavour, endpoint)
         VALUES ($1, NULL, 'Built-in registry', 'builtin', 'builtin', $2)
         ON CONFLICT (id) DO UPDATE
            SET endpoint = EXCLUDED.endpoint, deleted_at = NULL, updated_at = now()
          WHERE p_registry.registries.endpoint IS DISTINCT FROM EXCLUDED.endpoint
             OR p_registry.registries.deleted_at IS NOT NULL",
    )
    .bind(BUILTIN_ID)
    .bind(endpoint)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Checks a registry's name: 1 to 64 characters, no control characters.
pub(crate) fn check_name(name: &str) -> Result<String, OneError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 || trimmed.chars().any(char::is_control) {
        return Err(OneError::invalid(
            "a registry's name has 1 to 64 characters",
        ));
    }
    Ok(trimmed.to_owned())
}

/// Checks an endpoint and normalises it.
pub(crate) fn check_endpoint(endpoint: &str) -> Result<String, OneError> {
    normalise_endpoint(endpoint).map_err(|e| OneError::invalid(e.0))
}

/// Checks a namespace (a repository prefix).
pub(crate) fn check_namespace(namespace: &str) -> Result<String, OneError> {
    let trimmed = namespace.trim().trim_matches('/');
    check_repository(trimmed).map_err(|e| OneError::invalid(format!("namespace: {}", e.0)))?;
    Ok(trimmed.to_owned())
}

/// Checks a PEM bundle: one or more certificates, at most 256 KiB.
pub(crate) fn check_ca_bundle(pem: &str) -> Result<String, OneError> {
    if pem.len() > 256 * 1024 || !pem.contains("-----BEGIN CERTIFICATE-----") {
        return Err(OneError::invalid(
            "a CA bundle is one or more PEM certificates, at most 256 KiB",
        ));
    }
    Ok(pem.to_owned())
}

async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    view: &Value,
) -> Result<(), OneError> {
    let payload = json!({
        "id": view["id"], "name": view["name"], "provider": view["provider"],
        "flavour": view["flavour"], "endpoint": view["endpoint"], "default_push": view["default_push"],
    });
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(topic(workspace), kind, payload),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

async fn audit(
    tx: &mut sqlx::PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    let entry = ever_one_audit::Entry::new(principal, action)
        .target(target.to_owned())
        .data(data)
        .in_workspace(workspace);
    ever_one_audit::record(tx, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

fn conflict_on_name(e: sqlx::Error) -> OneError {
    match &e {
        sqlx::Error::Database(db) if db.constraint() == Some("registries_name") => {
            OneError::conflict("a registry of this workspace already has that name")
        }
        // Two writes making a default at once: the second one loses.
        sqlx::Error::Database(db) if db.constraint() == Some("registries_default_push") => {
            OneError::conflict(
                "another registry became the default push registry at the same time: try again",
            )
        }
        _ => pg(e),
    }
}

/// Creates a registry of `workspace`.
/// Unsets the workspace's default push registry (other than `keep`), announcing each change, so
/// a new default can take over: a workspace has at most one.
async fn hand_over_default(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    keep: Option<&str>,
) -> Result<(), OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_registry.registries SET default_push = false, updated_at = now() \
         WHERE workspace_id = $1 AND default_push AND deleted_at IS NULL \
           AND ($2::text IS NULL OR id <> $2) RETURNING {COLUMNS}"
    )))
    .bind(workspace.to_string())
    .bind(keep)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for row in &rows {
        let view = view(row).map_err(pg)?;
        announce(&mut *tx, workspace, "registry.updated", &view).await?;
    }
    Ok(())
}

pub(crate) async fn create(
    pool: &PgPool,
    sealer: &Sealer,
    principal: &Principal,
    workspace: WorkspaceId,
    new: NewRegistry,
) -> Result<Value, OneError> {
    let id = ever_one_resources_api::ids::new_id("reg");
    let (username, ciphertext) = match &new.credential {
        Some(c) => (
            Some(c.username.clone()),
            Some(
                sealer
                    .seal_str(&c.secret, &aad(&id))
                    .map_err(|e| OneError::Internal(e.to_string()))?,
            ),
        ),
        None => (None, None),
    };
    let mut tx = pool.begin().await.map_err(pg)?;
    if new.default_push {
        hand_over_default(&mut tx, workspace, None).await?;
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_registry.registries (id, workspace_id, name, provider, flavour, endpoint, namespace, \
         username, credential_sealed, ca_bundle, default_push, allow_delete, created_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) RETURNING {COLUMNS}"
    )))
    .bind(&id)
    .bind(workspace.to_string())
    .bind(&new.name)
    .bind(&new.provider)
    .bind(new.flavour.as_str())
    .bind(&new.endpoint)
    .bind(&new.namespace)
    .bind(&username)
    .bind(&ciphertext)
    .bind(&new.ca_bundle)
    .bind(new.default_push)
    .bind(new.allow_delete)
    .bind(principal.account().map(|a| a.to_string()))
    .fetch_one(&mut *tx)
    .await
    .map_err(conflict_on_name)?;
    let view = view(&row).map_err(pg)?;
    announce(&mut tx, workspace, "registry.created", &view).await?;
    audit(&mut tx, principal, workspace, "registry.create", &id, json!({ "name": new.name, "provider": new.provider, "flavour": new.flavour.as_str(), "endpoint": new.endpoint })).await?;
    tx.commit().await.map_err(pg)?;
    Ok(view)
}

/// A change to an optional field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Field<T> {
    /// Left as it is.
    #[default]
    Keep,
    /// Emptied.
    Clear,
    /// Set to this.
    Set(T),
}

impl<T> Field<T> {
    /// Whether the field changes.
    pub(crate) const fn changes(&self) -> bool {
        !matches!(self, Self::Keep)
    }

    /// The value it is set to, if any.
    pub(crate) const fn value(&self) -> Option<&T> {
        match self {
            Self::Set(v) => Some(v),
            Self::Keep | Self::Clear => None,
        }
    }

    /// The value it is set to, if any, owned.
    pub(crate) fn into_value(self) -> Option<T> {
        match self {
            Self::Set(v) => Some(v),
            Self::Keep | Self::Clear => None,
        }
    }
}

/// What an update changes (`None` keeps a field).
#[derive(Debug, Default)]
pub(crate) struct Patch {
    pub(crate) name: Option<String>,
    pub(crate) endpoint: Option<String>,
    pub(crate) namespace: Field<String>,
    pub(crate) credential: Field<Credential>,
    pub(crate) ca_bundle: Field<String>,
    pub(crate) default_push: Option<bool>,
    pub(crate) allow_delete: Option<bool>,
}

/// A row of the workspace's own (not the built-in one), locked for a write.
async fn own_row(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<sqlx::postgres::PgRow, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_registry.registries WHERE id = $1 AND deleted_at IS NULL \
         AND (workspace_id = $2 OR workspace_id IS NULL) FOR UPDATE"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("registry {id}")))?;
    if row
        .try_get::<Option<String>, _>("workspace_id")
        .map_err(pg)?
        .is_none()
    {
        return Err(OneError::forbidden(
            "the built-in registry is the installation's: a workspace cannot change it",
        ));
    }
    Ok(row)
}

/// Updates a registry of `workspace`.
pub(crate) async fn update(
    pool: &PgPool,
    sealer: &Sealer,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
    patch: Patch,
) -> Result<Value, OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    let _ = own_row(&mut tx, workspace, id).await?;
    if patch.default_push == Some(true) {
        hand_over_default(&mut tx, workspace, Some(id)).await?;
    }
    let (set_credential, username, ciphertext) = match &patch.credential {
        Field::Keep => (false, None, None),
        Field::Clear => (true, None, None),
        Field::Set(c) => (
            true,
            Some(c.username.clone()),
            Some(
                sealer
                    .seal_str(&c.secret, &aad(id))
                    .map_err(|e| OneError::Internal(e.to_string()))?,
            ),
        ),
    };
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_registry.registries SET \
           name = COALESCE($2, name), \
           endpoint = COALESCE($3, endpoint), \
           namespace = CASE WHEN $4 THEN $5 ELSE namespace END, \
           username = CASE WHEN $6 THEN $7 ELSE username END, \
           credential_sealed = CASE WHEN $6 THEN $8 ELSE credential_sealed END, \
           ca_bundle = CASE WHEN $9 THEN $10 ELSE ca_bundle END, \
           default_push = COALESCE($11, default_push), \
           allow_delete = COALESCE($12, allow_delete), \
           updated_at = now() \
         WHERE id = $1 RETURNING {COLUMNS}"
    )))
    .bind(id)
    .bind(&patch.name)
    .bind(&patch.endpoint)
    .bind(patch.namespace.changes())
    .bind(patch.namespace.value())
    .bind(set_credential)
    .bind(&username)
    .bind(&ciphertext)
    .bind(patch.ca_bundle.changes())
    .bind(patch.ca_bundle.value())
    .bind(patch.default_push)
    .bind(patch.allow_delete)
    .fetch_one(&mut *tx)
    .await
    .map_err(conflict_on_name)?;
    let view = view(&row).map_err(pg)?;
    announce(&mut tx, workspace, "registry.updated", &view).await?;
    let changed: Vec<&str> = [
        ("name", patch.name.is_some()),
        ("endpoint", patch.endpoint.is_some()),
        ("namespace", patch.namespace.changes()),
        ("credential", patch.credential.changes()),
        ("ca_bundle", patch.ca_bundle.changes()),
        ("default_push", patch.default_push.is_some()),
        ("allow_delete", patch.allow_delete.is_some()),
    ]
    .into_iter()
    .filter_map(|(f, set)| set.then_some(f))
    .collect();
    audit(
        &mut tx,
        principal,
        workspace,
        "registry.update",
        id,
        json!({ "changed": changed }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(view)
}

/// Removes a registry of `workspace` (its row stays, marked deleted; images in it are untouched).
pub(crate) async fn delete(
    pool: &PgPool,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Value, OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    let _ = own_row(&mut tx, workspace, id).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_registry.registries SET deleted_at = now(), default_push = false, updated_at = now() \
         WHERE id = $1 RETURNING {COLUMNS}"
    )))
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let view = view(&row).map_err(pg)?;
    announce(&mut tx, workspace, "registry.deleted", &view).await?;
    audit(
        &mut tx,
        principal,
        workspace,
        "registry.delete",
        id,
        json!({ "name": view["name"] }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "deleted": true }))
}

/// A registry the workspace can see, opened for its provider (the credential unsealed).
pub(crate) async fn config(
    pool: &PgPool,
    sealer: &Sealer,
    workspace: WorkspaceId,
    id: &str,
) -> Result<RegistryConfig, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_registry.registries \
         WHERE id = $1 AND (workspace_id = $2 OR workspace_id IS NULL) AND deleted_at IS NULL"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("registry {id}")))?;
    let username: Option<String> = row.try_get("username").map_err(pg)?;
    let ciphertext: Option<String> = row.try_get("credential_sealed").map_err(pg)?;
    let credential = match ciphertext {
        Some(ciphertext) => Some(Credential {
            username: username.unwrap_or_default(),
            secret: sealer.open_str(&ciphertext, &aad(id)).map_err(|_| {
                OneError::Internal(format!(
                    "the credential of registry {id} cannot be opened with this installation's keys"
                ))
            })?,
        }),
        None => None,
    };
    let flavour: String = row.try_get("flavour").map_err(pg)?;
    let owner: Option<String> = row.try_get("workspace_id").map_err(pg)?;
    Ok(RegistryConfig {
        id: id.to_owned(),
        workspace: owner.and_then(|w| w.parse().ok()),
        provider: row.try_get("provider").map_err(pg)?,
        flavour: Flavour::parse(&flavour).unwrap_or(Flavour::Generic),
        endpoint: row.try_get("endpoint").map_err(pg)?,
        namespace: row.try_get("namespace").map_err(pg)?,
        credential,
        ca_bundle: row.try_get("ca_bundle").map_err(pg)?,
    })
}
