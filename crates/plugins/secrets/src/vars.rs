//! The `p_secrets.variables` rows (spec 030 / H09 decisions 3–7): reading and writing one scope's
//! variables. Plain values are sealed with the key ring, bound to the row
//! (`secrets-variables:{id}`); secret values never reach this table.

use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::DbError;
use ever_one_secrets_api::config::{Scope, VariableKind, VariablePhase};
use serde::Serialize;
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// The associated data a plain value is sealed under (also `sealed_columns()`).
pub(crate) fn value_aad(id: &str) -> String {
    format!("secrets-variables:{id}")
}

/// Where a variable lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Place {
    pub(crate) scope: Scope,
    pub(crate) project_id: Option<String>,
    pub(crate) environment_id: Option<String>,
    pub(crate) environment_name: Option<String>,
    pub(crate) resource_id: Option<String>,
}

/// One variable row.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags are the variable's own (decision 7)"
)]
pub(crate) struct Variable {
    pub(crate) id: String,
    pub(crate) place: Place,
    pub(crate) name: String,
    pub(crate) kind: VariableKind,
    /// The sealed plain value (plain values and plain file content).
    pub(crate) value_sealed: Option<String>,
    pub(crate) backend: Option<String>,
    /// The version the value has in its backend (decision 20); `None` when unknown.
    pub(crate) value_version: Option<String>,
    /// An external variable's key: `{binding, path, key}` (decision 19).
    pub(crate) external: Option<Value>,
    /// A generated variable's generator; on a sibling it made, whose sibling it is.
    pub(crate) generator: Option<Value>,
    pub(crate) file: Option<Value>,
    pub(crate) phase: VariablePhase,
    pub(crate) inherit: bool,
    pub(crate) multiline: bool,
    pub(crate) literal: bool,
    pub(crate) required: bool,
    pub(crate) description: Option<String>,
    pub(crate) position: i32,
    pub(crate) version: i64,
    pub(crate) updated_by: Option<String>,
    pub(crate) updated_at: OffsetDateTime,
}

impl Variable {
    /// Whether its value is secret by kind (a reference may still be secret through its parts).
    pub(crate) fn secret_by_kind(&self) -> bool {
        match self.kind {
            VariableKind::Secret | VariableKind::Generated | VariableKind::External => true,
            VariableKind::File => self
                .file
                .as_ref()
                .and_then(|f| f.get("secret"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            VariableKind::Plain | VariableKind::Reference => false,
        }
    }

    /// The plain value, opened.
    ///
    /// # Errors
    /// A value sealed under a key the ring no longer holds.
    pub(crate) fn plain_value(&self, sealer: &Sealer) -> Result<Option<String>, OneError> {
        self.value_sealed
            .as_deref()
            .map(|sealed| {
                sealer
                    .open_str(sealed, &value_aad(&self.id))
                    .map_err(|e| OneError::Internal(format!("secrets: a variable's value: {e}")))
            })
            .transpose()
    }
}

pub(crate) const COLUMNS: &str = "id, workspace_id, scope, project_id, environment_id, \
     environment_name, resource_id, name, kind, value_sealed, backend, value_version, external, \
     generator, file, phase, inherit, multiline, literal, required, description, position, version, \
     created_by, updated_by, created_at, updated_at";

pub(crate) fn variable(r: &PgRow) -> Result<Variable, OneError> {
    let scope: String = r.try_get("scope").map_err(pg)?;
    let kind: String = r.try_get("kind").map_err(pg)?;
    let phase: String = r.try_get("phase").map_err(pg)?;
    Ok(Variable {
        id: r.try_get("id").map_err(pg)?,
        place: Place {
            scope: Scope::parse(&scope)
                .ok_or_else(|| OneError::internal(format!("a variable's scope `{scope}`")))?,
            project_id: r.try_get("project_id").map_err(pg)?,
            environment_id: r.try_get("environment_id").map_err(pg)?,
            environment_name: r.try_get("environment_name").map_err(pg)?,
            resource_id: r.try_get("resource_id").map_err(pg)?,
        },
        name: r.try_get("name").map_err(pg)?,
        kind: VariableKind::parse(&kind)
            .ok_or_else(|| OneError::internal(format!("a variable's kind `{kind}`")))?,
        value_sealed: r.try_get("value_sealed").map_err(pg)?,
        backend: r.try_get("backend").map_err(pg)?,
        value_version: r.try_get("value_version").map_err(pg)?,
        external: r.try_get("external").map_err(pg)?,
        generator: r.try_get("generator").map_err(pg)?,
        file: r.try_get("file").map_err(pg)?,
        phase: VariablePhase::parse(&phase)
            .ok_or_else(|| OneError::internal(format!("a variable's phase `{phase}`")))?,
        inherit: r.try_get("inherit").map_err(pg)?,
        multiline: r.try_get("multiline").map_err(pg)?,
        literal: r.try_get("literal").map_err(pg)?,
        required: r.try_get("required").map_err(pg)?,
        description: r.try_get("description").map_err(pg)?,
        position: r.try_get("position").map_err(pg)?,
        version: r.try_get("version").map_err(pg)?,
        updated_by: r.try_get("updated_by").map_err(pg)?,
        updated_at: r.try_get("updated_at").map_err(pg)?,
    })
}

/// The live variables of exactly one place, by position then name.
pub(crate) async fn at_place(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    place: &Place,
) -> Result<Vec<Variable>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND scope = $2
            AND project_id IS NOT DISTINCT FROM $3
            AND environment_id IS NOT DISTINCT FROM $4
            AND environment_name IS NOT DISTINCT FROM $5
            AND resource_id IS NOT DISTINCT FROM $6
          ORDER BY position, name"
    )))
    .bind(workspace.to_string())
    .bind(place.scope.as_str())
    .bind(&place.project_id)
    .bind(&place.environment_id)
    .bind(&place.environment_name)
    .bind(&place.resource_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(variable).collect()
}

/// The live variables of a scope, every environment name included (a project's shared values,
/// for the listing).
pub(crate) async fn in_scope(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    scope: Scope,
    project_id: Option<&str>,
) -> Result<Vec<Variable>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND scope = $2
            AND project_id IS NOT DISTINCT FROM $3
          ORDER BY environment_name NULLS FIRST, position, name"
    )))
    .bind(workspace.to_string())
    .bind(scope.as_str())
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(variable).collect()
}

/// Up to `limit` of a workspace's own secret and generated variables after the id `after`, by id
/// (spec 082: the paged read of
/// [`ever_one_secrets_api::config::ResolveConfig::workspace_secrets_page`]).
pub(crate) async fn workspace_secrets_after(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<Variable>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND scope = $2 AND project_id IS NULL
            AND kind IN ('secret', 'generated') AND ($3::text IS NULL OR id > $3)
          ORDER BY id LIMIT $4"
    )))
    .bind(workspace.to_string())
    .bind(Scope::Workspace.as_str())
    .bind(after)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(variable).collect()
}

/// Moves the workspace's generation (spec 082), in the caller's transaction: every change
/// that sends `variables.changed` or `bindings.changed` for it calls this beside the event, so a
/// redactor built from the workspace's values before the change is known to be stale.
pub(crate) async fn bump_generation(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_secrets.generations (workspace_id, generation) VALUES ($1, 1)
         ON CONFLICT (workspace_id) DO UPDATE SET generation = p_secrets.generations.generation + 1",
    )
    .bind(workspace.to_string())
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The workspace's generation ([`bump_generation`]): 0 when it never changed.
pub(crate) async fn generation(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<i64, OneError> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT generation FROM p_secrets.generations WHERE workspace_id = $1")
            .bind(workspace.to_string())
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?;
    Ok(found.unwrap_or(0))
}

/// One live variable by id.
pub(crate) async fn by_id(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    lock: bool,
) -> Result<Option<Variable>, OneError> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.variables
          WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL{lock}"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(variable)
    .transpose()
}

/// One live variable by name at a place.
pub(crate) async fn by_name(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    place: &Place,
    name: &str,
    lock: bool,
) -> Result<Option<Variable>, OneError> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND scope = $2
            AND project_id IS NOT DISTINCT FROM $3
            AND environment_id IS NOT DISTINCT FROM $4
            AND environment_name IS NOT DISTINCT FROM $5
            AND resource_id IS NOT DISTINCT FROM $6
            AND name = $7{lock}"
    )))
    .bind(workspace.to_string())
    .bind(place.scope.as_str())
    .bind(&place.project_id)
    .bind(&place.environment_id)
    .bind(&place.environment_name)
    .bind(&place.resource_id)
    .bind(name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(variable)
    .transpose()
}

/// How many live variables a place holds.
pub(crate) async fn count_at(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    place: &Place,
) -> Result<i64, OneError> {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND scope = $2
            AND project_id IS NOT DISTINCT FROM $3
            AND environment_id IS NOT DISTINCT FROM $4
            AND environment_name IS NOT DISTINCT FROM $5
            AND resource_id IS NOT DISTINCT FROM $6",
    )
    .bind(workspace.to_string())
    .bind(place.scope.as_str())
    .bind(&place.project_id)
    .bind(&place.environment_id)
    .bind(&place.environment_name)
    .bind(&place.resource_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// What a resource's configuration may draw on (decision 5): its own rows, its environment's,
/// and its project's and the workspace's (unnarrowed or narrowed to its environment's name).
/// One indexed read (constitution V).
pub(crate) async fn candidates(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
    environment_id: &str,
    environment_name: &str,
    resource_id: &str,
) -> Result<Vec<Variable>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND (
                (scope = 'resource' AND resource_id = $5)
             OR (scope = 'environment' AND environment_id = $3)
             OR (scope = 'project' AND project_id = $2
                 AND (environment_name IS NULL OR environment_name = $4))
             OR (scope = 'workspace' AND (environment_name IS NULL OR environment_name = $4)))"
    )))
    .bind(workspace.to_string())
    .bind(project_id)
    .bind(environment_id)
    .bind(environment_name)
    .bind(resource_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(variable).collect()
}

/// The environment names a shared variable of this name is narrowed to elsewhere (to name the
/// refusal of decision 7: "scoped to `production`").
pub(crate) async fn narrowed_elsewhere(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    scope: Scope,
    project_id: Option<&str>,
    name: &str,
) -> Result<Vec<String>, OneError> {
    sqlx::query_scalar(
        "SELECT DISTINCT environment_name FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND scope = $2
            AND project_id IS NOT DISTINCT FROM $3 AND name = $4
            AND environment_name IS NOT NULL
          ORDER BY environment_name",
    )
    .bind(workspace.to_string())
    .bind(scope.as_str())
    .bind(project_id)
    .bind(name)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)
}

/// A variable to write (insert or replace by id).
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags are the variable's own (decision 7)"
)]
pub(crate) struct Write<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) place: &'a Place,
    pub(crate) name: &'a str,
    pub(crate) kind: VariableKind,
    pub(crate) value_sealed: Option<&'a str>,
    pub(crate) backend: Option<&'a str>,
    pub(crate) value_version: Option<&'a str>,
    pub(crate) external: Option<&'a Value>,
    pub(crate) generator: Option<&'a Value>,
    pub(crate) file: Option<&'a Value>,
    pub(crate) phase: VariablePhase,
    pub(crate) inherit: bool,
    pub(crate) multiline: bool,
    pub(crate) literal: bool,
    pub(crate) required: bool,
    pub(crate) description: Option<&'a str>,
    pub(crate) position: i32,
    pub(crate) actor: Option<&'a str>,
}

/// Inserts a new variable; `false` when the name is taken at that place (the unique index).
pub(crate) async fn insert(conn: &mut PgConnection, w: &Write<'_>) -> Result<bool, OneError> {
    let done = sqlx::query(
        "INSERT INTO p_secrets.variables
             (id, workspace_id, scope, project_id, environment_id, environment_name, resource_id,
              name, kind, value_sealed, backend, external, generator, file, phase, inherit,
              multiline, literal, required, description, position, version, created_by,
              updated_by, value_version)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18,
                 $19, $20, $21, 1, $22, $22, $23)
         ON CONFLICT DO NOTHING",
    )
    .bind(w.id)
    .bind(w.workspace.to_string())
    .bind(w.place.scope.as_str())
    .bind(&w.place.project_id)
    .bind(&w.place.environment_id)
    .bind(&w.place.environment_name)
    .bind(&w.place.resource_id)
    .bind(w.name)
    .bind(w.kind.as_str())
    .bind(w.value_sealed)
    .bind(w.backend)
    .bind(w.external)
    .bind(w.generator)
    .bind(w.file)
    .bind(w.phase.as_str())
    .bind(w.inherit)
    .bind(w.multiline)
    .bind(w.literal)
    .bind(w.required)
    .bind(w.description)
    .bind(w.position)
    .bind(w.actor)
    .bind(w.value_version)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// What a write does to the backend value of a secret, generated or secret-file variable
/// ([`retire`]).
enum Retiring<'a> {
    /// Its row is written again with this backend and version (a set).
    Rewritten {
        backend: Option<&'a str>,
        version: Option<&'a str>,
    },
    /// Its backend value moves to this version (a rotation; `None`: it stays).
    Rotated(Option<&'a str>),
    /// It is removed (an unset).
    Removed,
}

/// Records, in the caller's transaction and before the write that replaces or removes it, where a
/// secret, generated or secret-file variable's backend value was (spec 082 / H61; a secret file's
/// content too): its backend and its version there, never the value. A value whose row never knew
/// its version is recorded only when the variable is removed: its backend's latest is then that
/// value.
async fn retire(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    how: Retiring<'_>,
) -> Result<(), OneError> {
    let (extra, binds): (&str, Vec<Option<&str>>) = match how {
        Retiring::Rewritten { backend, version } => (
            "AND value_version IS NOT NULL
             AND (backend IS DISTINCT FROM $3 OR value_version IS DISTINCT FROM $4)",
            vec![backend, version],
        ),
        Retiring::Rotated(None) => return Ok(()),
        Retiring::Rotated(Some(version)) => (
            "AND value_version IS NOT NULL AND value_version IS DISTINCT FROM $3",
            vec![Some(version)],
        ),
        Retiring::Removed => ("", Vec::new()),
    };
    let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_secrets.retired_values (workspace_id, variable_id, name, backend, value_version)
         SELECT workspace_id, id, name, backend, value_version FROM p_secrets.variables
          WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL AND backend IS NOT NULL
            AND (kind IN ('secret', 'generated')
                 OR (kind = 'file' AND file->>'secret' = 'true')) {extra}"
    )))
    .bind(workspace.to_string())
    .bind(id);
    for bind in binds {
        query = query.bind(bind);
    }
    query.execute(&mut *conn).await.map_err(pg)?;
    Ok(())
}

/// A value a workspace's variable held until it was replaced or removed
/// ([`retired_after`]).
#[derive(Debug, Clone)]
pub(crate) struct Retired {
    /// The record's own number (the cursor).
    pub(crate) seq: i64,
    pub(crate) variable_id: String,
    pub(crate) name: String,
    pub(crate) backend: String,
    pub(crate) value_version: Option<String>,
}

/// Up to `limit` values a workspace's variables (every scope) held until a write replaced or
/// removed them at or after `since`, after the record `after`, in the order they were recorded.
pub(crate) async fn retired_after(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    since: OffsetDateTime,
    after: Option<i64>,
    limit: i64,
) -> Result<Vec<Retired>, OneError> {
    let rows = sqlx::query(
        "SELECT seq, variable_id, name, backend, value_version FROM p_secrets.retired_values
          WHERE workspace_id = $1 AND retired_at >= $2 AND ($3::bigint IS NULL OR seq > $3)
          ORDER BY seq LIMIT $4",
    )
    .bind(workspace.to_string())
    .bind(since)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|row| {
            Ok(Retired {
                seq: row.try_get("seq").map_err(pg)?,
                variable_id: row.try_get("variable_id").map_err(pg)?,
                name: row.try_get("name").map_err(pg)?,
                backend: row.try_get("backend").map_err(pg)?,
                value_version: row.try_get("value_version").map_err(pg)?,
            })
        })
        .collect()
}

/// Replaces an existing variable's content, bumping its version; the new version. A secret value
/// it replaces (another backend or version) is recorded as retired ([`retire`]).
pub(crate) async fn update(conn: &mut PgConnection, w: &Write<'_>) -> Result<i64, OneError> {
    retire(
        conn,
        w.workspace,
        w.id,
        Retiring::Rewritten {
            backend: w.backend,
            version: w.value_version,
        },
    )
    .await?;
    sqlx::query_scalar(
        "UPDATE p_secrets.variables
            SET kind = $3, value_sealed = $4, backend = $5, external = $6, generator = $7,
                file = $8, phase = $9, inherit = $10, multiline = $11, literal = $12,
                required = $13, description = $14, position = $15, version = version + 1,
                updated_by = $16, updated_at = now(), value_version = $17
          WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL
         RETURNING version",
    )
    .bind(w.workspace.to_string())
    .bind(w.id)
    .bind(w.kind.as_str())
    .bind(w.value_sealed)
    .bind(w.backend)
    .bind(w.external)
    .bind(w.generator)
    .bind(w.file)
    .bind(w.phase.as_str())
    .bind(w.inherit)
    .bind(w.multiline)
    .bind(w.literal)
    .bind(w.required)
    .bind(w.description)
    .bind(w.position)
    .bind(w.actor)
    .bind(w.value_version)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("no such variable"))
}

/// Bumps a variable's version because its value changed in its backend (a rotation), replacing
/// its sealed value, or the version its value has in its backend, when one is given; the new
/// version. A backend value it replaces is recorded as retired ([`retire`]).
pub(crate) async fn touch(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    value_sealed: Option<&str>,
    value_version: Option<&str>,
    actor: Option<&str>,
) -> Result<i64, OneError> {
    retire(conn, workspace, id, Retiring::Rotated(value_version)).await?;
    sqlx::query_scalar(
        "UPDATE p_secrets.variables
            SET value_sealed = COALESCE($3, value_sealed),
                value_version = COALESCE($4, value_version), version = version + 1,
                updated_by = $5, updated_at = now()
          WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL
         RETURNING version",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(value_sealed)
    .bind(value_version)
    .bind(actor)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("no such variable"))
}

/// Soft-deletes a variable (its secret value stays in the backend for pinned releases until the
/// versions' retention removes it, decision 20), recording its secret value as retired
/// ([`retire`]).
pub(crate) async fn tombstone(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    actor: Option<&str>,
) -> Result<bool, OneError> {
    retire(conn, workspace, id, Retiring::Removed).await?;
    Ok(sqlx::query(
        "UPDATE p_secrets.variables
            SET deleted_at = now(), updated_by = $3, updated_at = now(), version = version + 1
          WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(actor)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1)
}

/// The per-resource settings (decisions 13, 23).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Settings {
    pub(crate) predefined: bool,
    pub(crate) config_change: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            predefined: true,
            config_change: "notify".into(),
        }
    }
}

/// A resource's settings (the defaults when it has none).
pub(crate) async fn settings(
    conn: &mut PgConnection,
    resource_id: &str,
) -> Result<Option<Settings>, OneError> {
    sqlx::query(
        "SELECT predefined, config_change FROM p_secrets.resource_settings WHERE resource_id = $1",
    )
    .bind(resource_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .map(|r| {
        Ok(Settings {
            predefined: r.try_get("predefined").map_err(pg)?,
            config_change: r.try_get("config_change").map_err(pg)?,
        })
    })
    .transpose()
}

/// Serialises writers of one resource's settings for the transaction (the row may not exist yet,
/// so there is nothing to lock but the resource's id).
pub(crate) async fn lock_settings(
    conn: &mut PgConnection,
    resource_id: &str,
) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("p_secrets.resource_settings:{resource_id}"))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Writes a resource's settings.
pub(crate) async fn save_settings(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    resource_id: &str,
    settings: &Settings,
    actor: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_secrets.resource_settings
             (resource_id, workspace_id, predefined, config_change, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (resource_id) DO UPDATE
            SET predefined = EXCLUDED.predefined, config_change = EXCLUDED.config_change,
                updated_by = EXCLUDED.updated_by, updated_at = now()",
    )
    .bind(resource_id)
    .bind(workspace.to_string())
    .bind(settings.predefined)
    .bind(&settings.config_change)
    .bind(actor)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}
