//! `p_sources` reads and writes. Every statement is scoped by workspace where a person's request
//! reaches it; the consumers read by the ids an event named and check the workspace themselves.

use ever_one_core::{OneError, WorkspaceId};
use ever_one_db::DbError;
use serde::Serialize;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

pub(crate) fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
}

/// A connection as stored (the credential stays sealed here).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Connection {
    pub(crate) id: String,
    #[serde(skip)]
    pub(crate) workspace_id: String,
    pub(crate) host: String,
    pub(crate) kind: String,
    pub(crate) label: String,
    pub(crate) external_ref: Option<String>,
    pub(crate) login: Option<String>,
    pub(crate) base_url: Option<String>,
    pub(crate) internal_url: Option<String>,
    #[serde(skip)]
    pub(crate) credential_sealed: Option<String>,
    pub(crate) host_key_fingerprint: Option<String>,
    /// The pinned host key's OpenSSH line (the fingerprint is what a person reads).
    #[serde(skip)]
    pub(crate) host_key: Option<String>,
    /// The public half of the key the platform generated (`ssh_key`): add it to the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) public_key: Option<String>,
    pub(crate) status: String,
    pub(crate) created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) created_at: OffsetDateTime,
    /// The workspace's own App the installation belongs to (`happ_…`), when it is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) app_id: Option<String>,
    /// That App as stored (`None` once it was removed): what the connection's tokens are minted
    /// with. Its key stays sealed here.
    #[serde(skip)]
    pub(crate) app: Option<StoredAppKey>,
}

/// A workspace App's key fields, read with the connection (the private key sealed).
#[derive(Debug, Clone)]
pub(crate) struct StoredAppKey {
    pub(crate) external_id: String,
    pub(crate) private_key_sealed: String,
    pub(crate) api_base: String,
    pub(crate) web_base: String,
}

/// The connection's columns, and its workspace App's key fields beside them (a removed App
/// reads as none).
const CONNECTION_COLUMNS: &str = "id, workspace_id, host, kind, label, external_ref, login, \
     base_url, internal_url, credential_sealed, host_key_fingerprint, host_key, public_key, status, \
     created_by, created_at, app_id, \
     (SELECT a.external_id FROM p_sources.apps a \
       WHERE a.id = app_id AND a.status = 'ready' AND a.deleted_at IS NULL) AS app_external_id, \
     (SELECT a.private_key_sealed FROM p_sources.apps a \
       WHERE a.id = app_id AND a.status = 'ready' AND a.deleted_at IS NULL) AS app_key_sealed, \
     (SELECT a.api_base FROM p_sources.apps a \
       WHERE a.id = app_id AND a.status = 'ready' AND a.deleted_at IS NULL) AS app_api_base, \
     (SELECT a.web_base FROM p_sources.apps a \
       WHERE a.id = app_id AND a.status = 'ready' AND a.deleted_at IS NULL) AS app_web_base";

fn connection(r: &PgRow) -> Result<Connection, OneError> {
    Ok(Connection {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        host: r.try_get("host").map_err(pg)?,
        kind: r.try_get("kind").map_err(pg)?,
        label: r.try_get("label").map_err(pg)?,
        external_ref: r.try_get("external_ref").map_err(pg)?,
        login: r.try_get("login").map_err(pg)?,
        base_url: r.try_get("base_url").map_err(pg)?,
        internal_url: r.try_get("internal_url").map_err(pg)?,
        credential_sealed: r.try_get("credential_sealed").map_err(pg)?,
        host_key_fingerprint: r.try_get("host_key_fingerprint").map_err(pg)?,
        host_key: r.try_get("host_key").map_err(pg)?,
        public_key: r.try_get("public_key").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        app_id: r.try_get("app_id").map_err(pg)?,
        app: match (
            r.try_get::<Option<String>, _>("app_external_id")
                .map_err(pg)?,
            r.try_get::<Option<String>, _>("app_key_sealed")
                .map_err(pg)?,
            r.try_get::<Option<String>, _>("app_api_base").map_err(pg)?,
            r.try_get::<Option<String>, _>("app_web_base").map_err(pg)?,
        ) {
            (Some(external_id), Some(private_key_sealed), Some(api_base), Some(web_base)) => {
                Some(StoredAppKey {
                    external_id,
                    private_key_sealed,
                    api_base,
                    web_base,
                })
            }
            _ => None,
        },
    })
}

/// A connection to insert.
pub(crate) struct NewConnection<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) host: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) label: &'a str,
    pub(crate) external_ref: Option<&'a str>,
    pub(crate) login: Option<&'a str>,
    pub(crate) base_url: Option<&'a str>,
    pub(crate) internal_url: Option<&'a str>,
    pub(crate) credential_sealed: Option<&'a str>,
    /// The server's host key, pinned on this first contact: `(OpenSSH line, fingerprint)`.
    pub(crate) host_key: Option<(&'a str, &'a str)>,
    pub(crate) public_key: Option<&'a str>,
    pub(crate) created_by: &'a str,
    /// The workspace's own App the installation belongs to.
    pub(crate) app_id: Option<&'a str>,
}

/// Inserts a connection; `None` when the host reference is already linked in the workspace.
pub(crate) async fn insert_connection(
    conn: &mut PgConnection,
    c: &NewConnection<'_>,
) -> Result<Option<Connection>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_sources.connections
             (id, workspace_id, host, kind, label, external_ref, login, base_url, internal_url,
              credential_sealed, created_by, host_key, host_key_fingerprint, host_key_pinned_at,
              public_key, app_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                 CASE WHEN $12::text IS NULL THEN NULL ELSE now() END, $14, $15)
         RETURNING {CONNECTION_COLUMNS}"
    )))
    .bind(c.id)
    .bind(c.workspace.to_string())
    .bind(c.host)
    .bind(c.kind)
    .bind(c.label)
    .bind(c.external_ref)
    .bind(c.login)
    .bind(c.base_url)
    .bind(c.internal_url)
    .bind(c.credential_sealed)
    .bind(c.created_by)
    .bind(c.host_key.map(|(line, _)| line))
    .bind(c.host_key.map(|(_, fingerprint)| fingerprint))
    .bind(c.public_key)
    .bind(c.app_id)
    .fetch_one(&mut *conn)
    .await;
    match row {
        Ok(row) => connection(&row).map(Some),
        Err(e) if is_unique_violation(&e) => Ok(None),
        Err(e) => Err(pg(e)),
    }
}

/// Pins a connection's server host key anew (a person accepted it) and clears
/// `host_key_changed`.
pub(crate) async fn pin_host_key(
    conn: &mut PgConnection,
    id: &str,
    key: &str,
    fingerprint: &str,
) -> Result<Option<Connection>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_sources.connections
            SET host_key = $2, host_key_fingerprint = $3, host_key_pinned_at = now(),
                status = CASE WHEN status = 'host_key_changed' THEN 'ok' ELSE status END,
                updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL
         RETURNING {CONNECTION_COLUMNS}"
    )))
    .bind(id)
    .bind(key)
    .bind(fingerprint)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.as_ref().map(connection).transpose()
}

/// The workspace's live connections, oldest first.
pub(crate) async fn list_connections(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Vec<Connection>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CONNECTION_COLUMNS} FROM p_sources.connections
          WHERE workspace_id = $1 AND deleted_at IS NULL ORDER BY created_at, id"
    )))
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .map(connection)
    .collect()
}

/// Takes the workspace's turn to make a public connection of `host`, until the transaction ends
/// (two flows planned together make one).
pub(crate) async fn lock_public(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    host: &str,
) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("sources:public:{workspace}:{host}"))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// The workspace's public (`none`, `ok`) connection of `host`, oldest first.
pub(crate) async fn public_connection(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    host: &str,
) -> Result<Option<Connection>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CONNECTION_COLUMNS} FROM p_sources.connections
          WHERE workspace_id = $1 AND host = $2 AND kind = 'none' AND status = 'ok'
            AND deleted_at IS NULL
          ORDER BY created_at, id LIMIT 1"
    )))
    .bind(workspace.to_string())
    .bind(host)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(connection)
    .transpose()
}

/// One live connection of the workspace (`FOR UPDATE` when `lock`).
pub(crate) async fn connection_by_id(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    lock: bool,
) -> Result<Option<Connection>, OneError> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CONNECTION_COLUMNS} FROM p_sources.connections
          WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL{lock}"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(connection)
    .transpose()
}

/// Soft-deletes a connection.
pub(crate) async fn delete_connection(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.connections SET deleted_at = now(), updated_at = now(),
                credential_sealed = NULL
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Sets a connection's status; whether it changed.
pub(crate) async fn set_connection_status(
    conn: &mut PgConnection,
    id: &str,
    status: &str,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_sources.connections SET status = $2, updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL AND status <> $2",
    )
    .bind(id)
    .bind(status)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// Stores a renewed credential.
/// An `oauth_app` connection a person authorized: its grant (sealed) and who it signs in as.
pub(crate) async fn authorized(
    conn: &mut PgConnection,
    id: &str,
    sealed: &str,
    login: Option<&str>,
) -> Result<Option<Connection>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_sources.connections
            SET credential_sealed = $2, login = $3, status = 'ok', updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL
         RETURNING {CONNECTION_COLUMNS}"
    )))
    .bind(id)
    .bind(sealed)
    .bind(login)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.as_ref().map(connection).transpose()
}

pub(crate) async fn set_connection_credential(
    conn: &mut PgConnection,
    id: &str,
    sealed: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.connections SET credential_sealed = $2, status = 'ok', updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(sealed)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// How many bindings use a connection.
pub(crate) async fn bindings_of_connection(
    conn: &mut PgConnection,
    id: &str,
) -> Result<i64, OneError> {
    sqlx::query_scalar("SELECT count(*) FROM p_sources.bindings WHERE connection_id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .map_err(pg)
}

/// A binding as stored.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Binding {
    pub(crate) resource_id: String,
    #[serde(skip)]
    pub(crate) workspace_id: String,
    pub(crate) project_id: String,
    pub(crate) environment_id: String,
    pub(crate) connection_id: String,
    pub(crate) host: String,
    pub(crate) repo_owner: String,
    pub(crate) repo_name: String,
    pub(crate) repo_external_id: Option<String>,
    pub(crate) ref_kind: String,
    pub(crate) ref_value: String,
    pub(crate) root_dir: String,
    pub(crate) watch_paths: Vec<String>,
    pub(crate) skip_markers: bool,
    pub(crate) auto: String,
    pub(crate) last_seen_sha: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) last_event_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) next_poll_at: Option<OffsetDateTime>,
    pub(crate) health: String,
    pub(crate) health_reason: Option<String>,
    /// How new commits are learnt of: `pending`, `app`, `webhook` or `poll`.
    pub(crate) delivery: String,
    pub(crate) delivery_reason: Option<String>,
    /// Why clones are not narrowed to the one repository, when they are not.
    pub(crate) clone_warning: Option<String>,
    pub(crate) generation: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) updated_at: OffsetDateTime,
}

const BINDING_COLUMNS: &str = "resource_id, workspace_id, project_id, environment_id, \
     connection_id, host, repo_owner, repo_name, repo_external_id, ref_kind, ref_value, root_dir, \
     watch_paths, skip_markers, auto, last_seen_sha, last_event_at, next_poll_at, health, \
     health_reason, delivery, delivery_reason, clone_warning, generation, updated_at";

fn binding(r: &PgRow) -> Result<Binding, OneError> {
    Ok(Binding {
        resource_id: r.try_get("resource_id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        project_id: r.try_get("project_id").map_err(pg)?,
        environment_id: r.try_get("environment_id").map_err(pg)?,
        connection_id: r.try_get("connection_id").map_err(pg)?,
        host: r.try_get("host").map_err(pg)?,
        repo_owner: r.try_get("repo_owner").map_err(pg)?,
        repo_name: r.try_get("repo_name").map_err(pg)?,
        repo_external_id: r.try_get("repo_external_id").map_err(pg)?,
        ref_kind: r.try_get("ref_kind").map_err(pg)?,
        ref_value: r.try_get("ref_value").map_err(pg)?,
        root_dir: r.try_get("root_dir").map_err(pg)?,
        watch_paths: r.try_get("watch_paths").map_err(pg)?,
        skip_markers: r.try_get("skip_markers").map_err(pg)?,
        auto: r.try_get("auto").map_err(pg)?,
        last_seen_sha: r.try_get("last_seen_sha").map_err(pg)?,
        last_event_at: r.try_get("last_event_at").map_err(pg)?,
        next_poll_at: r.try_get("next_poll_at").map_err(pg)?,
        health: r.try_get("health").map_err(pg)?,
        health_reason: r.try_get("health_reason").map_err(pg)?,
        delivery: r.try_get("delivery").map_err(pg)?,
        delivery_reason: r.try_get("delivery_reason").map_err(pg)?,
        clone_warning: r.try_get("clone_warning").map_err(pg)?,
        generation: r.try_get("generation").map_err(pg)?,
        updated_at: r.try_get("updated_at").map_err(pg)?,
    })
}

/// A binding to write (the mirror of one resource's Git source).
#[derive(Debug, Clone)]
pub(crate) struct NewBinding {
    pub(crate) resource_id: String,
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: String,
    pub(crate) environment_id: String,
    pub(crate) connection_id: String,
    pub(crate) host: String,
    pub(crate) repo_owner: String,
    pub(crate) repo_name: String,
    pub(crate) repo_external_id: Option<String>,
    pub(crate) ref_kind: String,
    pub(crate) ref_value: String,
    pub(crate) root_dir: String,
    pub(crate) watch_paths: Vec<String>,
    pub(crate) skip_markers: bool,
    pub(crate) auto: String,
    pub(crate) poll_interval_s: Option<i32>,
    pub(crate) generation: i64,
}

/// Writes a binding unless the stored one mirrors a newer generation. When the repository or the
/// ref changes, `head` becomes the last seen commit and health resets to `health`. Whether it
/// wrote.
pub(crate) async fn upsert_binding(
    conn: &mut PgConnection,
    b: &NewBinding,
    head: Option<&str>,
    health: &str,
    health_reason: Option<&str>,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "INSERT INTO p_sources.bindings
             (resource_id, workspace_id, project_id, environment_id, connection_id, host,
              repo_owner, repo_name, repo_external_id, ref_kind, ref_value, root_dir, watch_paths,
              skip_markers, auto, poll_interval_s, generation, last_seen_sha, health, health_reason)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18,
                 $19, $20)
         ON CONFLICT (resource_id) DO UPDATE SET
             project_id = EXCLUDED.project_id,
             environment_id = EXCLUDED.environment_id,
             connection_id = EXCLUDED.connection_id,
             host = EXCLUDED.host,
             repo_owner = EXCLUDED.repo_owner,
             repo_name = EXCLUDED.repo_name,
             repo_external_id = COALESCE(EXCLUDED.repo_external_id, p_sources.bindings.repo_external_id),
             root_dir = EXCLUDED.root_dir,
             watch_paths = EXCLUDED.watch_paths,
             skip_markers = EXCLUDED.skip_markers,
             auto = EXCLUDED.auto,
             poll_interval_s = EXCLUDED.poll_interval_s,
             generation = EXCLUDED.generation,
             -- A new repository or ref starts from its current head and a fresh health.
             last_seen_sha = CASE
                 WHEN p_sources.bindings.connection_id IS DISTINCT FROM EXCLUDED.connection_id
                   OR lower(p_sources.bindings.repo_owner) <> lower(EXCLUDED.repo_owner)
                   OR lower(p_sources.bindings.repo_name) <> lower(EXCLUDED.repo_name)
                   OR p_sources.bindings.ref_kind <> EXCLUDED.ref_kind
                   OR p_sources.bindings.ref_value <> EXCLUDED.ref_value
                 THEN EXCLUDED.last_seen_sha ELSE p_sources.bindings.last_seen_sha END,
             health = CASE WHEN p_sources.bindings.health = 'paused' AND EXCLUDED.health = 'ok'
                           THEN p_sources.bindings.health ELSE EXCLUDED.health END,
             health_reason = CASE WHEN p_sources.bindings.health = 'paused' AND EXCLUDED.health = 'ok'
                           THEN p_sources.bindings.health_reason ELSE EXCLUDED.health_reason END,
             -- Another connection or repository is provisioned afresh.
             delivery = CASE
                 WHEN p_sources.bindings.connection_id IS DISTINCT FROM EXCLUDED.connection_id
                   OR lower(p_sources.bindings.repo_owner) <> lower(EXCLUDED.repo_owner)
                   OR lower(p_sources.bindings.repo_name) <> lower(EXCLUDED.repo_name)
                 THEN 'pending' ELSE p_sources.bindings.delivery END,
             ref_kind = EXCLUDED.ref_kind,
             ref_value = EXCLUDED.ref_value,
             updated_at = now()
         WHERE p_sources.bindings.generation <= EXCLUDED.generation",
    )
    .bind(&b.resource_id)
    .bind(b.workspace.to_string())
    .bind(&b.project_id)
    .bind(&b.environment_id)
    .bind(&b.connection_id)
    .bind(&b.host)
    .bind(&b.repo_owner)
    .bind(&b.repo_name)
    .bind(&b.repo_external_id)
    .bind(&b.ref_kind)
    .bind(&b.ref_value)
    .bind(&b.root_dir)
    .bind(&b.watch_paths)
    .bind(b.skip_markers)
    .bind(&b.auto)
    .bind(b.poll_interval_s)
    .bind(b.generation)
    .bind(head)
    .bind(health)
    .bind(health_reason)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// Removes a binding; the removed row.
pub(crate) async fn delete_binding(
    conn: &mut PgConnection,
    resource_id: &str,
) -> Result<Option<Binding>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM p_sources.bindings WHERE resource_id = $1 RETURNING {BINDING_COLUMNS}"
    )))
    .bind(resource_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(binding)
    .transpose()
}

/// One binding; scoped to `workspace` when given.
pub(crate) async fn binding_by_resource(
    conn: &mut PgConnection,
    workspace: Option<WorkspaceId>,
    resource_id: &str,
) -> Result<Option<Binding>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {BINDING_COLUMNS} FROM p_sources.bindings
          WHERE resource_id = $1 AND ($2::text IS NULL OR workspace_id = $2)"
    )))
    .bind(resource_id)
    .bind(workspace.map(|w| w.to_string()))
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(binding)
    .transpose()
}

/// The bindings a push to a repository may concern: by the host's stable id when the event
/// carries one (a renamed repository keeps its bindings), otherwise by name; only `workspace`'s
/// when the event names one (a per-workspace hook).
pub(crate) async fn bindings_for_repo(
    conn: &mut PgConnection,
    host: &str,
    repo_external_id: Option<&str>,
    owner: &str,
    name: &str,
    workspace: Option<WorkspaceId>,
) -> Result<Vec<Binding>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {BINDING_COLUMNS} FROM p_sources.bindings
          WHERE host = $1
            AND (($2::text IS NOT NULL AND repo_external_id = $2)
                 OR (lower(repo_owner) = lower($3) AND lower(repo_name) = lower($4)
                     AND ($2::text IS NULL OR repo_external_id IS NULL)))
            AND ($5::text IS NULL OR workspace_id = $5)
          ORDER BY resource_id"
    )))
    .bind(host)
    .bind(repo_external_id)
    .bind(owner)
    .bind(name)
    .bind(workspace.map(|w| w.to_string()))
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .map(binding)
    .collect()
}

/// Advances a binding's last seen commit from `previous` to `head` (compare-and-set: a delivery
/// raced by another one, or a redelivery, changes nothing); whether it moved. A repository found
/// under a new name is recorded at the same time.
pub(crate) async fn advance(
    conn: &mut PgConnection,
    resource_id: &str,
    previous: Option<&str>,
    head: &str,
    renamed: Option<(&str, &str)>,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_sources.bindings
            SET last_seen_sha = $3, last_event_at = now(), updated_at = now(),
                repo_owner = COALESCE($4, repo_owner), repo_name = COALESCE($5, repo_name)
          WHERE resource_id = $1 AND last_seen_sha IS NOT DISTINCT FROM $2
            AND last_seen_sha IS DISTINCT FROM $3",
    )
    .bind(resource_id)
    .bind(previous)
    .bind(head)
    .bind(renamed.map(|(o, _)| o))
    .bind(renamed.map(|(_, n)| n))
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// Sets a binding's health; whether it changed.
pub(crate) async fn set_health(
    conn: &mut PgConnection,
    resource_id: &str,
    health: &str,
    reason: Option<&str>,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_sources.bindings SET health = $2, health_reason = $3, updated_at = now()
          WHERE resource_id = $1 AND health IS DISTINCT FROM $2",
    )
    .bind(resource_id)
    .bind(health)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// Sets the health of every binding of a connection (optionally only those on the named
/// repositories) from one state to another; the rows that changed.
pub(crate) async fn set_health_of_connection(
    conn: &mut PgConnection,
    connection_id: &str,
    repos: Option<&[String]>,
    from: &[&str],
    to: &str,
    reason: Option<&str>,
) -> Result<Vec<Binding>, OneError> {
    let from: Vec<String> = from.iter().map(|s| (*s).to_owned()).collect();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_sources.bindings SET health = $4, health_reason = $5, updated_at = now()
          WHERE connection_id = $1 AND health = ANY($3)
            AND ($2::text[] IS NULL OR lower(repo_owner || '/' || repo_name) = ANY($2))
      RETURNING {BINDING_COLUMNS}"
    )))
    .bind(connection_id)
    .bind(repos)
    .bind(&from)
    .bind(to)
    .bind(reason)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .map(binding)
    .collect()
}

/// The live `installation` connections of a host's app installation, in every workspace.
pub(crate) async fn connections_of_installation(
    conn: &mut PgConnection,
    host: &str,
    installation: &str,
) -> Result<Vec<Connection>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CONNECTION_COLUMNS} FROM p_sources.connections
          WHERE host = $1 AND kind = 'installation' AND external_ref = $2 AND deleted_at IS NULL"
    )))
    .bind(host)
    .bind(installation)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .map(connection)
    .collect()
}

/// How many bindings use a (connection, repository) pair.
pub(crate) async fn bindings_on_repo(
    conn: &mut PgConnection,
    connection_id: &str,
    owner: &str,
    name: &str,
) -> Result<i64, OneError> {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_sources.bindings
          WHERE connection_id = $1 AND lower(repo_owner) = lower($2) AND lower(repo_name) = lower($3)",
    )
    .bind(connection_id)
    .bind(owner)
    .bind(name)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Records how the bindings of a pair learn of new commits.
pub(crate) async fn set_delivery(
    conn: &mut PgConnection,
    connection_id: &str,
    owner: &str,
    name: &str,
    delivery: &str,
    reason: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.bindings
            SET delivery = $4, delivery_reason = $5, updated_at = now(),
                next_poll_at = CASE WHEN $4 = 'poll' THEN COALESCE(next_poll_at, now()) ELSE NULL END
          WHERE connection_id = $1 AND lower(repo_owner) = lower($2) AND lower(repo_name) = lower($3)",
    )
    .bind(connection_id)
    .bind(owner)
    .bind(name)
    .bind(delivery)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Records why the clones of a pair's bindings are not narrowed (`None`: they are).
pub(crate) async fn set_clone_warning(
    conn: &mut PgConnection,
    connection_id: &str,
    owner: &str,
    name: &str,
    warning: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.bindings SET clone_warning = $4, updated_at = now()
          WHERE connection_id = $1 AND lower(repo_owner) = lower($2) AND lower(repo_name) = lower($3)",
    )
    .bind(connection_id)
    .bind(owner)
    .bind(name)
    .bind(warning)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A host webhook as stored (the secret stays sealed here).
#[derive(Debug, Clone)]
pub(crate) struct Hook {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) connection_id: Option<String>,
    pub(crate) repo_owner: Option<String>,
    pub(crate) repo_name: Option<String>,
    pub(crate) repo_external_id: Option<String>,
    pub(crate) secret_sealed: Option<String>,
    pub(crate) external_hook_id: Option<String>,
    pub(crate) url: Option<String>,
    pub(crate) state: String,
    pub(crate) state_reason: Option<String>,
    pub(crate) failures: i32,
    pub(crate) last_delivery_at: Option<OffsetDateTime>,
}

const HOOK_COLUMNS: &str = "id, workspace_id, connection_id, repo_owner, repo_name, \
     repo_external_id, secret_sealed, external_hook_id, url, state, state_reason, failures, \
     last_delivery_at";

fn hook(r: &PgRow) -> Result<Hook, OneError> {
    Ok(Hook {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        connection_id: r.try_get("connection_id").map_err(pg)?,
        repo_owner: r.try_get("repo_owner").map_err(pg)?,
        repo_name: r.try_get("repo_name").map_err(pg)?,
        repo_external_id: r.try_get("repo_external_id").map_err(pg)?,
        secret_sealed: r.try_get("secret_sealed").map_err(pg)?,
        external_hook_id: r.try_get("external_hook_id").map_err(pg)?,
        url: r.try_get("url").map_err(pg)?,
        state: r.try_get("state").map_err(pg)?,
        state_reason: r.try_get("state_reason").map_err(pg)?,
        failures: r.try_get("failures").map_err(pg)?,
        last_delivery_at: r.try_get("last_delivery_at").map_err(pg)?,
    })
}

/// The host webhook of a (connection, repository) pair.
pub(crate) async fn hook_for_repo(
    conn: &mut PgConnection,
    connection_id: &str,
    owner: &str,
    name: &str,
) -> Result<Option<Hook>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {HOOK_COLUMNS} FROM p_sources.hooks
          WHERE kind = 'host' AND connection_id = $1
            AND lower(repo_owner) = lower($2) AND lower(repo_name) = lower($3)"
    )))
    .bind(connection_id)
    .bind(owner)
    .bind(name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(hook)
    .transpose()
}

/// A host webhook by the id in its delivery URL.
pub(crate) async fn hook_by_id(
    conn: &mut PgConnection,
    host: &str,
    id: &str,
) -> Result<Option<Hook>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {HOOK_COLUMNS} FROM p_sources.hooks WHERE kind = 'host' AND host = $1 AND id = $2"
    )))
    .bind(host)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(hook)
    .transpose()
}

/// A host webhook to reserve before it exists on the host.
pub(crate) struct NewHook<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace_id: &'a str,
    pub(crate) connection_id: &'a str,
    pub(crate) host: &'a str,
    pub(crate) repo_owner: &'a str,
    pub(crate) repo_name: &'a str,
    pub(crate) secret_sealed: &'a str,
}

/// Reserves a pair's hook (`pending`).
pub(crate) async fn insert_hook(conn: &mut PgConnection, h: &NewHook<'_>) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_sources.hooks
             (id, workspace_id, kind, connection_id, host, repo_owner, repo_name, secret_sealed)
         VALUES ($1, $2, 'host', $3, $4, $5, $6, $7)",
    )
    .bind(h.id)
    .bind(h.workspace_id)
    .bind(h.connection_id)
    .bind(h.host)
    .bind(h.repo_owner)
    .bind(h.repo_name)
    .bind(h.secret_sealed)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Records that the host has the hook.
pub(crate) async fn set_hook_installed(
    conn: &mut PgConnection,
    id: &str,
    installed: &ever_one_vcs_api::HookRef,
    repo_external_id: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.hooks
            SET state = 'installed', state_reason = NULL, external_hook_id = $2, url = $3,
                repo_external_id = COALESCE($4, repo_external_id), failures = 0,
                failures_since = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(&installed.external_id)
    .bind(&installed.url)
    .bind(repo_external_id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Records that the host refused the hook.
pub(crate) async fn set_hook_refused(
    conn: &mut PgConnection,
    id: &str,
    reason: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.hooks SET state = 'refused', state_reason = $2, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Forgets a hook.
pub(crate) async fn delete_hook(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_sources.hooks WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Counts a delivery: one that verified clears the failures, one that did not adds to them.
pub(crate) async fn hook_delivered(
    conn: &mut PgConnection,
    host: &str,
    id: &str,
    verified: bool,
) -> Result<(), OneError> {
    let sql = if verified {
        "UPDATE p_sources.hooks
            SET last_delivery_at = now(), failures = 0, failures_since = NULL, updated_at = now()
          WHERE kind = 'host' AND host = $1 AND id = $2"
    } else {
        "UPDATE p_sources.hooks
            SET failures = failures + 1, failures_since = COALESCE(failures_since, now()),
                updated_at = now()
          WHERE kind = 'host' AND host = $1 AND id = $2"
    };
    sqlx::query(sql)
        .bind(host)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// A pair's provisioned clone credential (sealed).
#[derive(Debug, Clone)]
pub(crate) struct CloneSecret {
    pub(crate) kind: String,
    pub(crate) secret_sealed: String,
    pub(crate) external_id: Option<String>,
    pub(crate) expires_at: Option<OffsetDateTime>,
}

/// The clone credential provisioned for a (connection, repository) pair.
pub(crate) async fn clone_secret(
    conn: &mut PgConnection,
    connection_id: &str,
    repo_key: &str,
) -> Result<Option<CloneSecret>, OneError> {
    let row = sqlx::query(
        "SELECT kind, secret_sealed, external_id, expires_at FROM p_sources.clone_credentials
          WHERE connection_id = $1 AND repo_key = $2",
    )
    .bind(connection_id)
    .bind(repo_key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok(CloneSecret {
            kind: r.try_get("kind").map_err(pg)?,
            secret_sealed: r.try_get("secret_sealed").map_err(pg)?,
            external_id: r.try_get("external_id").map_err(pg)?,
            expires_at: r.try_get("expires_at").map_err(pg)?,
        })
    })
    .transpose()
}

/// Stores (or replaces) a pair's clone credential.
pub(crate) async fn put_clone_secret(
    conn: &mut PgConnection,
    connection_id: &str,
    repo_key: &str,
    kind: &str,
    sealed: &str,
    external_id: Option<&str>,
    expires_at: Option<OffsetDateTime>,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_sources.clone_credentials
             (connection_id, repo_key, kind, secret_sealed, external_id, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (connection_id, repo_key) DO UPDATE SET
             kind = EXCLUDED.kind, secret_sealed = EXCLUDED.secret_sealed,
             external_id = EXCLUDED.external_id, expires_at = EXCLUDED.expires_at,
             created_at = now()",
    )
    .bind(connection_id)
    .bind(repo_key)
    .bind(kind)
    .bind(sealed)
    .bind(external_id)
    .bind(expires_at)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Forgets a pair's clone credential.
pub(crate) async fn delete_clone_secret(
    conn: &mut PgConnection,
    connection_id: &str,
    repo_key: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "DELETE FROM p_sources.clone_credentials WHERE connection_id = $1 AND repo_key = $2",
    )
    .bind(connection_id)
    .bind(repo_key)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Records a repository's new name on a binding (a rename or transfer found by its stable id);
/// whether the name changed. The pair is provisioned afresh.
pub(crate) async fn rename_binding(
    conn: &mut PgConnection,
    resource_id: &str,
    owner: &str,
    name: &str,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_sources.bindings
            SET repo_owner = $2, repo_name = $3, delivery = 'pending', updated_at = now()
          WHERE resource_id = $1
            AND (lower(repo_owner) <> lower($2) OR lower(repo_name) <> lower($3))",
    )
    .bind(resource_id)
    .bind(owner)
    .bind(name)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// Hands the bindings of a webhook that has been failing for 30 minutes to the poller
/// (`webhook_failing`), and takes them back once a delivery verified again (decision 21).
pub(crate) async fn sync_webhook_health(conn: &mut PgConnection) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.bindings b
            SET health = 'webhook_failing',
                health_reason = 'the webhook has not verified a delivery for 30 minutes: polling',
                next_poll_at = COALESCE(b.next_poll_at, now()), updated_at = now()
           FROM p_sources.hooks h
          WHERE h.kind = 'host' AND h.connection_id = b.connection_id
            AND lower(h.repo_owner) = lower(b.repo_owner) AND lower(h.repo_name) = lower(b.repo_name)
            AND h.failures > 0 AND h.failures_since < now() - interval '30 minutes'
            AND b.delivery = 'webhook' AND b.health = 'ok'",
    )
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    sqlx::query(
        "UPDATE p_sources.bindings b
            SET health = 'ok', health_reason = NULL, next_poll_at = NULL, updated_at = now()
           FROM p_sources.hooks h
          WHERE h.kind = 'host' AND h.connection_id = b.connection_id
            AND lower(h.repo_owner) = lower(b.repo_owner) AND lower(h.repo_name) = lower(b.repo_name)
            AND h.failures = 0 AND b.delivery = 'webhook' AND b.health = 'webhook_failing'",
    )
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Claims the bindings due for a poll (decision 21) and writes when each is due next, in the
/// caller's short transaction: rows another worker holds are skipped. A binding that is polled
/// as a rule (`delivery = poll`, or a failing webhook) is due again after its interval (two
/// minutes by default); one made due once (its generic webhook was called) is not.
pub(crate) async fn claim_polls(
    conn: &mut PgConnection,
    limit: i64,
) -> Result<Vec<Binding>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_sources.bindings
            SET next_poll_at = CASE
                    WHEN delivery = 'poll' OR health = 'webhook_failing'
                    THEN now() + make_interval(secs => COALESCE(poll_interval_s, 120))
                    ELSE NULL END
          WHERE resource_id IN (
                SELECT resource_id FROM p_sources.bindings
                 WHERE next_poll_at IS NOT NULL AND next_poll_at <= now()
                   AND health IN ('ok', 'webhook_failing') AND ref_kind <> 'commit'
                 ORDER BY next_poll_at LIMIT $1 FOR UPDATE SKIP LOCKED)
      RETURNING {BINDING_COLUMNS}"
    )))
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .map(binding)
    .collect()
}

/// Makes a resource's binding due for a poll now.
pub(crate) async fn poll_now(conn: &mut PgConnection, resource_id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.bindings SET next_poll_at = now(), updated_at = now()
          WHERE resource_id = $1",
    )
    .bind(resource_id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A generic webhook as a call needs it.
#[derive(Debug, Clone)]
pub(crate) struct GitHook {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) resource_id: Option<String>,
    pub(crate) secret_sealed: Option<String>,
    /// Blocked now (decision 21's throttle).
    pub(crate) blocked: bool,
}

fn git_hook(r: &PgRow) -> Result<GitHook, OneError> {
    Ok(GitHook {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        resource_id: r.try_get("resource_id").map_err(pg)?,
        secret_sealed: r.try_get("secret_sealed").map_err(pg)?,
        blocked: r.try_get("blocked").map_err(pg)?,
    })
}

const GIT_HOOK_COLUMNS: &str = "id, workspace_id, resource_id, secret_sealed, \
     (blocked_until IS NOT NULL AND blocked_until > now()) AS blocked";

/// A resource's generic webhook.
pub(crate) async fn git_hook_of_resource(
    conn: &mut PgConnection,
    resource_id: &str,
) -> Result<Option<GitHook>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GIT_HOOK_COLUMNS} FROM p_sources.hooks
          WHERE kind = 'git' AND resource_id = $1 FOR UPDATE"
    )))
    .bind(resource_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(git_hook)
    .transpose()
}

/// A generic webhook by the id in its URL, locked for the call that counts on it.
pub(crate) async fn git_hook_for_call(
    conn: &mut PgConnection,
    id: &str,
) -> Result<Option<GitHook>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GIT_HOOK_COLUMNS} FROM p_sources.hooks WHERE kind = 'git' AND id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(git_hook)
    .transpose()
}

/// Creates a resource's generic webhook, or replaces its secret (a rotation also lifts a block).
/// A second hook for the same resource (two creates at once) is a conflict.
pub(crate) async fn put_git_hook(
    conn: &mut PgConnection,
    id: &str,
    workspace_id: &str,
    resource_id: &str,
    secret_sealed: &str,
) -> Result<(), OneError> {
    let put = sqlx::query(
        "INSERT INTO p_sources.hooks (id, workspace_id, kind, resource_id, secret_sealed, state)
         VALUES ($1, $2, 'git', $3, $4, 'installed')
         ON CONFLICT (id) DO UPDATE SET
             secret_sealed = EXCLUDED.secret_sealed, failures = 0, failures_since = NULL,
             blocked_until = NULL, updated_at = now()",
    )
    .bind(id)
    .bind(workspace_id)
    .bind(resource_id)
    .bind(secret_sealed)
    .execute(&mut *conn)
    .await;
    match put {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(OneError::Conflict(
            "hook-exists: this resource already has a webhook; rotate its secret instead".into(),
        )),
        Err(e) => Err(pg(e)),
    }
}

/// Records a verified call.
pub(crate) async fn git_hook_verified(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_sources.hooks
            SET last_delivery_at = now(), failures = 0, failures_since = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Counts a call that did not verify, within a window of `window_minutes`; at `max` failures the
/// hook is blocked for `block_minutes`. Whether this call started a block.
pub(crate) async fn git_hook_failed(
    conn: &mut PgConnection,
    id: &str,
    window_minutes: i32,
    max: i32,
    block_minutes: i32,
) -> Result<bool, OneError> {
    let blocked: bool = sqlx::query_scalar(
        "WITH counted AS (
             SELECT CASE WHEN failures_since IS NULL
                           OR failures_since < now() - make_interval(mins => $2)
                         THEN 1 ELSE failures + 1 END AS n,
                    CASE WHEN failures_since IS NULL
                           OR failures_since < now() - make_interval(mins => $2)
                         THEN now() ELSE failures_since END AS since
               FROM p_sources.hooks WHERE id = $1)
         UPDATE p_sources.hooks h
            SET failures = c.n, failures_since = c.since,
                blocked_until = CASE WHEN c.n >= $3 THEN now() + make_interval(mins => $4)
                                     ELSE h.blocked_until END,
                updated_at = now()
           FROM counted c
          WHERE h.id = $1
      RETURNING c.n >= $3",
    )
    .bind(id)
    .bind(window_minutes)
    .bind(max)
    .bind(block_minutes)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(blocked)
}

/// Forgets a resource's generic webhook.
pub(crate) async fn delete_git_hook(
    conn: &mut PgConnection,
    resource_id: &str,
) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_sources.hooks WHERE kind = 'git' AND resource_id = $1")
        .bind(resource_id)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}
