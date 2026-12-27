//! Rows of `p_resources`: environments and resources. Projects are named by id only; their facts
//! come through the project-registry contract. Every query of a workspace's rows names the
//! workspace, so an id from another workspace reads as absent (the tenancy rule).

use ever_one_core::{OneError, WorkspaceId};
use ever_one_db::{DbError, PgConnection, PgPool};
use ever_one_project_registry_api::ProjectRef;
use ever_one_resources_api::ids;
use ever_one_resources_api::labels::{Labels, Selector};
use ever_one_resources_api::model::{BUILT_IN_ENVIRONMENTS, EnvironmentKind};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// Whether a storage error is a unique violation (a name taken meanwhile).
pub(crate) fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
}

/// Creates the built-in environments projects are missing (decision 4): `production`
/// (protected), `preview` and `development`. Idempotent, one statement for any number of
/// projects; returns how many rows it created.
///
/// # Errors
/// Storage failures.
pub(crate) async fn ensure_builtins(
    conn: &mut PgConnection,
    projects: &[ProjectRef],
) -> Result<u64, OneError> {
    let (mut ids_, mut workspaces, mut project_ids, mut names, mut kinds) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for project in projects {
        for name in BUILT_IN_ENVIRONMENTS {
            ids_.push(ids::new_id(ids::ENVIRONMENT));
            workspaces.push(project.workspace.to_string());
            project_ids.push(project.id.clone());
            names.push(name.to_owned());
            kinds.push(EnvironmentKind::of_name(name).as_str().to_owned());
        }
    }
    if ids_.is_empty() {
        return Ok(0);
    }
    let done = sqlx::query(
        "INSERT INTO p_resources.environments (id, workspace_id, project_id, name, kind, protected)
         SELECT x.id, x.ws, x.pid, x.name, x.kind, x.kind = 'production'
           FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[])
                AS x(id, ws, pid, name, kind)
          WHERE NOT EXISTS (SELECT 1 FROM p_resources.environments e
                             WHERE e.project_id = x.pid AND e.name = x.name
                               AND e.deleted_at IS NULL)
         ON CONFLICT DO NOTHING",
    )
    .bind(&ids_)
    .bind(&workspaces)
    .bind(&project_ids)
    .bind(&names)
    .bind(&kinds)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected())
}

/// An environment as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Environment {
    /// `env_<ULID>`.
    pub id: String,
    /// The project's id.
    pub project_id: String,
    /// Unique in the project.
    pub name: String,
    /// `production`, `preview`, `development` or `custom`.
    pub kind: String,
    /// Protected (spec H23 adds approvals on top).
    pub protected: bool,
    /// Where new resources of the environment are placed unless they say otherwise.
    pub default_placement: Option<Value>,
    /// Labels.
    pub labels: Value,
    /// `platform` or `ever.yml` (a Zero project's custom environment, mirrored from Git).
    pub source: String,
    /// Settings other plugins read through the catalog (`deploy`: spec 031's deploy windows,
    /// queue default and group concurrency).
    pub settings: Value,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Updated.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

const ENVIRONMENT_COLUMNS: &str = "id, project_id, name, kind, protected, default_placement, \
     labels, source, settings, created_at, updated_at";

fn environment(r: &PgRow) -> Result<Environment, OneError> {
    Ok(Environment {
        id: r.try_get("id").map_err(pg)?,
        project_id: r.try_get("project_id").map_err(pg)?,
        name: r.try_get("name").map_err(pg)?,
        kind: r.try_get("kind").map_err(pg)?,
        protected: r.try_get("protected").map_err(pg)?,
        default_placement: r.try_get("default_placement").map_err(pg)?,
        labels: r.try_get("labels").map_err(pg)?,
        source: r.try_get("source").map_err(pg)?,
        settings: r.try_get("settings").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        updated_at: r.try_get("updated_at").map_err(pg)?,
    })
}

/// A project's live environments, built-ins first, then by name.
pub(crate) async fn environments(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
) -> Result<Vec<Environment>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ENVIRONMENT_COLUMNS} FROM p_resources.environments
          WHERE workspace_id = $1 AND project_id = $2 AND deleted_at IS NULL
          ORDER BY CASE kind WHEN 'production' THEN 0 WHEN 'preview' THEN 1
                             WHEN 'development' THEN 2 ELSE 3 END, name"
    )))
    .bind(workspace.to_string())
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(environment).collect()
}

/// One live environment by id, in the workspace.
pub(crate) async fn environment_by_id(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Environment>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ENVIRONMENT_COLUMNS} FROM p_resources.environments
          WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(environment)
    .transpose()
}

/// One live environment by name, in a project.
pub(crate) async fn environment_by_name(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
    name: &str,
) -> Result<Option<Environment>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ENVIRONMENT_COLUMNS} FROM p_resources.environments
          WHERE workspace_id = $1 AND project_id = $2 AND name = $3 AND deleted_at IS NULL"
    )))
    .bind(workspace.to_string())
    .bind(project_id)
    .bind(name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(environment)
    .transpose()
}

/// A new environment row.
pub(crate) struct NewEnvironment<'a> {
    pub(crate) project: &'a ProjectRef,
    pub(crate) name: &'a str,
    pub(crate) protected: bool,
    pub(crate) default_placement: Option<&'a Value>,
    pub(crate) labels: &'a Labels,
    pub(crate) source: &'a str,
    pub(crate) created_by: Option<String>,
}

/// Inserts a custom environment; `None` when the name is taken. A taken name does not abort the
/// caller's transaction (`ON CONFLICT DO NOTHING`), so it can read what holds the name.
pub(crate) async fn insert_environment(
    conn: &mut PgConnection,
    e: &NewEnvironment<'_>,
) -> Result<Option<Environment>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_resources.environments
             (id, workspace_id, project_id, name, kind, protected, default_placement, labels,
              source, created_by)
         VALUES ($1, $2, $3, $4, 'custom', $5, $6, $7, $8, $9)
         ON CONFLICT DO NOTHING
         RETURNING {ENVIRONMENT_COLUMNS}"
    )))
    .bind(ids::new_id(ids::ENVIRONMENT))
    .bind(e.project.workspace.to_string())
    .bind(&e.project.id)
    .bind(e.name)
    .bind(e.protected)
    .bind(e.default_placement)
    .bind(ever_one_resources_api::labels::to_json(e.labels))
    .bind(e.source)
    .bind(&e.created_by)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(environment)
    .transpose()
}

/// Writes an environment's settable fields.
pub(crate) async fn update_environment(
    conn: &mut PgConnection,
    id: &str,
    protected: bool,
    default_placement: Option<&Value>,
    labels: &Labels,
    settings: &Value,
) -> Result<Environment, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_resources.environments
            SET protected = $2, default_placement = $3, labels = $4, settings = $5,
                updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL
         RETURNING {ENVIRONMENT_COLUMNS}"
    )))
    .bind(id)
    .bind(protected)
    .bind(default_placement)
    .bind(ever_one_resources_api::labels::to_json(labels))
    .bind(settings)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("environment"))?;
    environment(&row)
}

/// Tombstones an environment.
pub(crate) async fn delete_environment(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_resources.environments SET deleted_at = now(), updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Locks a live environment for its deletion (`FOR UPDATE`, which waits for every transaction
/// that holds it for a new resource, see [`hold_for_new`]); `false` when it is deleted already.
pub(crate) async fn lock_environment(conn: &mut PgConnection, id: &str) -> Result<bool, OneError> {
    let found: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM p_resources.environments WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(found.is_some())
}

/// The text of the advisory lock that orders a project's deletion with the resources added to it
/// (spec 022 / H01, Q-H01-9), for `pg_advisory_xact_lock(hashtextextended(<text>, 0))`: taken
/// shared by every transaction that makes a live resource ([`hold_for_new`]), and exclusively
/// while the projects plugin deletes the project ([`hold_project`]).
pub(crate) fn project_lock(project_id: &str) -> String {
    format!("resources.project:{project_id}")
}

/// Holds a project against new resources for its deletion: its lock exclusively, until this
/// transaction ends (so it waits for every resource being made in it to commit or roll back).
pub(crate) async fn hold_project(
    conn: &mut PgConnection,
    project_id: &str,
) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(project_lock(project_id))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Holds a project and one of its environments for a new live resource, in the transaction that
/// makes it (spec 022 / H01, Q-H01-9: never a resource in a deleted environment or project): the
/// project's lock shared (its deletion holds it exclusively, [`hold_project`]), then the
/// environment's row (`FOR KEY SHARE`: its deletion's `FOR UPDATE` waits for this transaction, and
/// this one waits for a deletion under way and then finds the row deleted). `false` when the
/// environment is deleted. The caller checks the project after this.
pub(crate) async fn hold_for_new(
    conn: &mut PgConnection,
    project_id: &str,
    environment_id: &str,
) -> Result<bool, OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(project_lock(project_id))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    let found: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM p_resources.environments
          WHERE id = $1 AND project_id = $2 AND deleted_at IS NULL FOR KEY SHARE",
    )
    .bind(environment_id)
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(found.is_some())
}

/// How many live resources of each kind a project holds (counts only: the caller may not read
/// them).
pub(crate) async fn held_in_project(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
) -> Result<Vec<(String, i64)>, OneError> {
    sqlx::query_as(
        "SELECT kind, count(*) FROM p_resources.resources
          WHERE workspace_id = $1 AND project_id = $2 AND deleted_at IS NULL
          GROUP BY kind ORDER BY kind",
    )
    .bind(workspace.to_string())
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)
}

/// How many live resources an environment holds.
pub(crate) async fn resources_in(
    conn: &mut PgConnection,
    environment_id: &str,
) -> Result<i64, OneError> {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_resources.resources
          WHERE environment_id = $1 AND deleted_at IS NULL",
    )
    .bind(environment_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// A resource as the API shows it.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts of one row: converging, prevent_destroy, disposable, untrusted"
)]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Resource {
    /// `res_<ULID>`.
    pub id: String,
    /// The project's id.
    pub project_id: String,
    /// The environment's id.
    pub environment_id: String,
    /// The environment's name.
    pub environment: String,
    /// The kind.
    pub kind: String,
    /// Unique in the environment.
    pub name: String,
    /// The desired spec (references, never secret values).
    pub spec: Value,
    /// The kind's spec version.
    pub spec_version: i32,
    /// Where it runs.
    pub placement: Option<Value>,
    /// What the target reports (written only by programs).
    pub status: Value,
    /// Increments with every spec or placement change.
    pub generation: i64,
    /// The generation the target has converged to.
    pub observed_generation: i64,
    /// Whether the target has not caught up yet (`generation != observed_generation`).
    pub converging: bool,
    /// Labels (part of the envelope, never of the workload).
    pub labels: Value,
    /// A delete refuses until it is cleared (decision 30).
    pub prevent_destroy: bool,
    /// Who created it.
    pub created_by: Option<String>,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Updated.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Deleted (a tombstone until `purge_after`).
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub deleted_at: Option<OffsetDateTime>,
    /// When the tombstone may be purged.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub purge_after: Option<OffsetDateTime>,
    /// A recorded "destroy without an export" confirmation (decision 11).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destroy_confirmed: Option<Value>,
    /// The release the resource runs now (`rel_…`), once one is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_release_id: Option<String>,
    /// A per-ref instance's ref (`pr:42`, `branch:feature/x`; spec 033 / H12); empty for a base
    /// resource.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ref_key: String,
    /// The template resource an instance copies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_of: Option<String>,
    /// When an instance expires (its preview's lifetime).
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<OffsetDateTime>,
    /// Its data is not exported before a destroy (H12 decision 17).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disposable: bool,
    /// Made for an untrusted head (H12 decision 11): no secrets, isolated builders, no hook.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub untrusted: bool,
    /// The workspace (not shown).
    #[serde(skip)]
    pub workspace_id: String,
}

impl Resource {
    /// Whether it is a per-ref instance (spec 033 / H12), which only the `previews` plugin makes
    /// and removes.
    #[must_use]
    pub(crate) fn is_instance(&self) -> bool {
        !self.ref_key.is_empty()
    }
}

const RESOURCE_COLUMNS: &str = "r.id, r.workspace_id, r.project_id, r.environment_id, \
     e.name AS environment, r.kind, r.name, r.spec, r.spec_version, r.placement, r.status, \
     r.generation, r.observed_generation, r.labels, r.prevent_destroy, r.created_by, \
     r.created_at, r.updated_at, r.deleted_at, r.purge_after, r.destroy_confirmed, \
     r.current_release_id, r.ref_key, r.preview_of, r.expires_at, r.disposable, r.untrusted";

const RESOURCE_FROM: &str =
    "p_resources.resources r JOIN p_resources.environments e ON e.id = r.environment_id";

fn resource(r: &PgRow) -> Result<Resource, OneError> {
    let generation: i64 = r.try_get("generation").map_err(pg)?;
    let observed_generation: i64 = r.try_get("observed_generation").map_err(pg)?;
    Ok(Resource {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        project_id: r.try_get("project_id").map_err(pg)?,
        environment_id: r.try_get("environment_id").map_err(pg)?,
        environment: r.try_get("environment").map_err(pg)?,
        kind: r.try_get("kind").map_err(pg)?,
        name: r.try_get("name").map_err(pg)?,
        spec: r.try_get("spec").map_err(pg)?,
        spec_version: r.try_get("spec_version").map_err(pg)?,
        placement: r.try_get("placement").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        generation,
        observed_generation,
        converging: generation != observed_generation,
        labels: r.try_get("labels").map_err(pg)?,
        prevent_destroy: r.try_get("prevent_destroy").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        updated_at: r.try_get("updated_at").map_err(pg)?,
        deleted_at: r.try_get("deleted_at").map_err(pg)?,
        purge_after: r.try_get("purge_after").map_err(pg)?,
        destroy_confirmed: r.try_get("destroy_confirmed").map_err(pg)?,
        current_release_id: r.try_get("current_release_id").map_err(pg)?,
        ref_key: r.try_get("ref_key").map_err(pg)?,
        preview_of: r.try_get("preview_of").map_err(pg)?,
        expires_at: r.try_get("expires_at").map_err(pg)?,
        disposable: r.try_get("disposable").map_err(pg)?,
        untrusted: r.try_get("untrusted").map_err(pg)?,
    })
}

/// What a resource list filters on.
#[derive(Debug, Default)]
pub(crate) struct ResourceFilter<'a> {
    pub(crate) project_id: Option<&'a str>,
    pub(crate) environment_id: Option<&'a str>,
    pub(crate) kind: Option<&'a str>,
    pub(crate) labels: Option<&'a Selector>,
    pub(crate) deleted: bool,
    pub(crate) limit: i64,
    /// Which per-ref instances (spec 033 / H12) the list holds: none by default.
    pub(crate) refs: Refs<'a>,
}

/// Which per-ref instances a list holds (spec 033).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) enum Refs<'a> {
    /// Base resources only (`ref_key = ''`): what every existing reader expects.
    #[default]
    Base,
    /// The instances of one ref only.
    Of(&'a str),
    /// Base resources and every instance.
    All,
}

/// A workspace's resources, by filter, newest first within each environment.
pub(crate) async fn resources(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    f: &ResourceFilter<'_>,
) -> Result<Vec<Resource>, OneError> {
    let (equals, exists) = f
        .labels
        .map_or((Value::Object(serde_json::Map::new()), Vec::new()), |s| {
            (s.containment(), s.exists.clone())
        });
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RESOURCE_COLUMNS} FROM {RESOURCE_FROM}
          WHERE r.workspace_id = $1
            AND ($2::text IS NULL OR r.project_id = $2)
            AND ($3::text IS NULL OR r.environment_id = $3)
            AND ($4::text IS NULL OR r.kind = $4)
            AND r.labels @> $5
            AND r.labels ?& $6
            AND (r.deleted_at IS NOT NULL) = $7
            AND ($9 OR r.ref_key = coalesce($10, ''))
          ORDER BY e.name, r.name, r.ref_key
          LIMIT $8"
    )))
    .bind(workspace.to_string())
    .bind(f.project_id)
    .bind(f.environment_id)
    .bind(f.kind)
    .bind(equals)
    .bind(exists)
    .bind(f.deleted)
    .bind(f.limit)
    .bind(matches!(f.refs, Refs::All))
    .bind(match f.refs {
        Refs::Of(key) => Some(key),
        Refs::Base | Refs::All => None,
    })
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(resource).collect()
}

/// One resource by id in the workspace (a tombstone too), optionally locked for an update.
pub(crate) async fn resource_by_id(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    lock: bool,
) -> Result<Option<Resource>, OneError> {
    let lock = if lock { " FOR UPDATE OF r" } else { "" };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RESOURCE_COLUMNS} FROM {RESOURCE_FROM}
          WHERE r.workspace_id = $1 AND r.id = $2{lock}"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(resource)
    .transpose()
}

/// One resource by id in any workspace, a tombstone too, locked for an update: a per-ref
/// instance the `previews` plugin removes (spec 033 / H12).
pub(crate) async fn resource_by_id_anywhere(
    conn: &mut PgConnection,
    id: &str,
) -> Result<Option<Resource>, OneError> {
    if !ids::is_id(id, ids::RESOURCE) {
        return Ok(None);
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RESOURCE_COLUMNS} FROM {RESOURCE_FROM} WHERE r.id = $1 FOR UPDATE OF r"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(resource)
    .transpose()
}

/// One live base resource by name in an environment (names are unique among an environment's
/// live resources of one ref): one indexed read, for references such as `${{ db.url }}` (spec
/// 030 / H09). Per-ref instances are not base resources (spec 033).
pub(crate) async fn resource_by_name(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment_id: &str,
    name: &str,
) -> Result<Option<Resource>, OneError> {
    resource_by_name_at(conn, workspace, environment_id, name, "").await
}

/// One live resource by name and ref in an environment (`ref_key` empty: the base resource).
pub(crate) async fn resource_by_name_at(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment_id: &str,
    name: &str,
    ref_key: &str,
) -> Result<Option<Resource>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RESOURCE_COLUMNS} FROM {RESOURCE_FROM}
          WHERE r.workspace_id = $1 AND r.environment_id = $2 AND r.name = $3
            AND r.ref_key = $4 AND r.deleted_at IS NULL
          LIMIT 1"
    )))
    .bind(workspace.to_string())
    .bind(environment_id)
    .bind(name)
    .bind(ref_key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(resource)
    .transpose()
}

/// One resource by id in any workspace, deleted ones included, for the `ResourceSpecs` slot
/// (spec 029 / H08): the caller checks the workspace against the event that named it.
pub(crate) async fn snapshot(
    conn: &mut PgConnection,
    id: &str,
) -> Result<Option<ever_one_resources_api::slots::ResourceSnapshot>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RESOURCE_COLUMNS} FROM {RESOURCE_FROM} WHERE r.id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let r = resource(&row)?;
    let workspace = r
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a resource row's workspace is not a workspace id"))?;
    Ok(Some(ever_one_resources_api::slots::ResourceSnapshot {
        id: r.id,
        workspace,
        project_id: r.project_id,
        environment_id: r.environment_id,
        environment: r.environment,
        kind: r.kind,
        name: r.name,
        spec: r.spec,
        generation: r.generation,
        deleted: r.deleted_at.is_some(),
        placement: r
            .placement
            .as_ref()
            .and_then(|p| ever_one_resources_api::model::PlacementSpec::parse(p).ok()),
        current_release_id: r.current_release_id,
        ref_key: r.ref_key,
        untrusted: r.untrusted,
    }))
}

/// A new resource row.
pub(crate) struct NewResource<'a> {
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: &'a str,
    pub(crate) environment_id: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) name: &'a str,
    pub(crate) spec: &'a Value,
    pub(crate) placement: Option<&'a Value>,
    pub(crate) labels: &'a Labels,
    pub(crate) prevent_destroy: bool,
    pub(crate) created_by: Option<String>,
    /// What makes it a per-ref instance (spec 033 / H12); `None` for a base resource.
    pub(crate) instance: Option<&'a InstanceRow<'a>>,
}

/// The envelope fields of a per-ref instance.
#[derive(Debug)]
pub(crate) struct InstanceRow<'a> {
    pub(crate) ref_key: &'a str,
    pub(crate) preview_of: &'a str,
    pub(crate) expires_at: Option<OffsetDateTime>,
    pub(crate) disposable: bool,
    pub(crate) untrusted: bool,
}

/// Inserts a resource; `None` when the name is taken in the environment (for its ref). A taken
/// name does not abort the caller's transaction (`ON CONFLICT DO NOTHING`).
pub(crate) async fn insert_resource(
    conn: &mut PgConnection,
    r: &NewResource<'_>,
) -> Result<Option<String>, OneError> {
    let id = ids::new_id(ids::RESOURCE);
    let done = sqlx::query(
        "INSERT INTO p_resources.resources
             (id, workspace_id, project_id, environment_id, kind, name, spec, placement, labels,
              prevent_destroy, created_by, ref_key, preview_of, expires_at, disposable,
              untrusted)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(r.workspace.to_string())
    .bind(r.project_id)
    .bind(r.environment_id)
    .bind(r.kind)
    .bind(r.name)
    .bind(r.spec)
    .bind(r.placement)
    .bind(ever_one_resources_api::labels::to_json(r.labels))
    .bind(r.prevent_destroy)
    .bind(&r.created_by)
    .bind(r.instance.map_or("", |i| i.ref_key))
    .bind(r.instance.map(|i| i.preview_of))
    .bind(r.instance.and_then(|i| i.expires_at))
    .bind(r.instance.is_some_and(|i| i.disposable))
    .bind(r.instance.is_some_and(|i| i.untrusted))
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok((done.rows_affected() == 1).then_some(id))
}

/// Marks an instance untrusted (H12 decision 11). Nothing ever clears the mark.
///
/// # Errors
/// Storage failures.
pub(crate) async fn mark_untrusted(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_resources.resources SET untrusted = true
          WHERE id = $1 AND ref_key <> '' AND NOT untrusted",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Writes a resource's envelope fields; the generation moves only when the spec or the
/// placement changed (decision 7).
pub(crate) async fn update_resource(
    conn: &mut PgConnection,
    id: &str,
    spec: &Value,
    placement: Option<&Value>,
    labels: &Labels,
    prevent_destroy: bool,
    bump: bool,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_resources.resources
            SET spec = $2, placement = $3, labels = $4, prevent_destroy = $5,
                generation = generation + CASE WHEN $6 THEN 1 ELSE 0 END, updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(spec)
    .bind(placement)
    .bind(ever_one_resources_api::labels::to_json(labels))
    .bind(prevent_destroy)
    .bind(bump)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Tombstones a resource for `grace_days`, recording a "destroy without export" confirmation
/// when one was given.
pub(crate) async fn tombstone_resource(
    conn: &mut PgConnection,
    id: &str,
    grace_days: i32,
    confirmed: Option<&Value>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_resources.resources
            SET deleted_at = now(), purge_after = now() + make_interval(days => $2),
                destroy_confirmed = $3, updated_at = now()
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(grace_days)
    .bind(confirmed)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Brings a tombstone back (same id); `false` when its name was taken meanwhile.
pub(crate) async fn restore_resource(conn: &mut PgConnection, id: &str) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_resources.resources
            SET deleted_at = NULL, purge_after = NULL, destroy_confirmed = NULL, updated_at = now()
          WHERE id = $1 AND deleted_at IS NOT NULL",
    )
    .bind(id)
    .execute(&mut *conn)
    .await;
    match done {
        Ok(_) => Ok(true),
        Err(err) if is_unique_violation(&err) => Ok(false),
        Err(err) => Err(pg(err)),
    }
}

/// Tombstones whose grace period is over and that a purge may remove, oldest first: never placed,
/// and either of a kind in `destroyable` (not data-bearing) or with a recorded destroy
/// confirmation. The ones it keeps are not read, so they never fill the batch ahead of the rest.
pub(crate) async fn purge_due(
    conn: &mut PgConnection,
    destroyable: &[&str],
    limit: i64,
) -> Result<Vec<Resource>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RESOURCE_COLUMNS} FROM {RESOURCE_FROM}
          WHERE r.deleted_at IS NOT NULL AND r.purge_after <= now()
            AND r.placement IS NULL
            AND (r.destroy_confirmed IS NOT NULL OR r.kind = ANY($1))
          ORDER BY r.purge_after
          LIMIT $2"
    )))
    .bind(destroyable)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(resource).collect()
}

/// How many tombstones past their grace period a purge keeps: placed (the destroy program of
/// spec H02 owns those), and data-bearing ones waiting for an export or a confirmation.
pub(crate) async fn purge_kept(
    conn: &mut PgConnection,
    destroyable: &[&str],
) -> Result<(usize, usize), OneError> {
    let (placed, waiting): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE placement IS NOT NULL),
                count(*) FILTER (WHERE placement IS NULL AND destroy_confirmed IS NULL
                                   AND NOT (kind = ANY($1)))
           FROM p_resources.resources
          WHERE deleted_at IS NOT NULL AND purge_after <= now()",
    )
    .bind(destroyable)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    Ok((
        usize::try_from(placed).unwrap_or_default(),
        usize::try_from(waiting).unwrap_or_default(),
    ))
}

/// Moves a tombstone whose purge failed `after` (an interval) later, behind the others.
pub(crate) async fn purge_later(pool: &PgPool, id: &str, after: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_resources.resources SET purge_after = now() + $2::interval
          WHERE id = $1 AND deleted_at IS NOT NULL",
    )
    .bind(id)
    .bind(after)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Writes the archive snapshot of a purged definition (decision 11a).
pub(crate) async fn archive(
    conn: &mut PgConnection,
    subject_id: &str,
    workspace_id: &str,
    kind: &str,
    snapshot: &Value,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_resources.archive (subject_id, workspace_id, kind, snapshot)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (subject_id) DO UPDATE SET snapshot = EXCLUDED.snapshot, purged_at = now()",
    )
    .bind(subject_id)
    .bind(workspace_id)
    .bind(kind)
    .bind(snapshot)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Deletes a purged resource's row (its releases go first).
pub(crate) async fn delete_resource_row(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_resources.resources WHERE id = $1 AND deleted_at IS NOT NULL")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Deletes archive snapshots older than `days`; how many.
pub(crate) async fn prune_archive(conn: &mut PgConnection, days: i32) -> Result<u64, OneError> {
    let done = sqlx::query(
        "DELETE FROM p_resources.archive WHERE purged_at < now() - make_interval(days => $1)",
    )
    .bind(days)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected())
}

/// The release rows of a resource, for its archive snapshot (decision 11a: references only, so
/// no secret value).
pub(crate) async fn releases_snapshot(
    conn: &mut PgConnection,
    resource_id: &str,
) -> Result<Value, OneError> {
    sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(to_jsonb(l) ORDER BY l.created_at), '[]'::jsonb)
           FROM p_resources.releases l WHERE l.resource_id = $1",
    )
    .bind(resource_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Deletes a purged resource's releases (the immutability trigger lets a purge through).
pub(crate) async fn delete_releases(
    conn: &mut PgConnection,
    resource_id: &str,
) -> Result<(), OneError> {
    crate::releases::allow_delete(conn).await?;
    sqlx::query("DELETE FROM p_resources.releases WHERE resource_id = $1")
        .bind(resource_id)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// A live resource by id, whatever its workspace, locked: the resource a release is created for.
pub(crate) async fn resource_for_release(
    conn: &mut PgConnection,
    id: &str,
) -> Result<Resource, OneError> {
    if !ids::is_id(id, ids::RESOURCE) {
        return Err(OneError::not_found("resource"));
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RESOURCE_COLUMNS} FROM {RESOURCE_FROM}
          WHERE r.id = $1 AND r.deleted_at IS NULL FOR SHARE OF r"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(resource)
    .transpose()?
    .ok_or_else(|| OneError::not_found("resource"))
}
