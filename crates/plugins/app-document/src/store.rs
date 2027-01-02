//! `p_app_document.documents`: the document of each commit of a resource, what was found, and
//! which one is in force (spec 089 / H68 decision 6, plan §1). The one in force is the document
//! of the commit the running release was built from: it follows `deployments`'s release pointer
//! ([`follow`]), so the store says what runs whatever order the releases finish in.

use ever_one_app_document::AppIssueCode;
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgConnection, PgPool};
use serde_json::{Value, json};
use sqlx::Row as _;

/// Rows kept per resource besides the one in force (decision 60).
const KEEP: i64 = 200;

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// Where a document stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// The document of the commit the running release was built from: what runs.
    InForce,
    /// It was in force; another release runs now.
    Superseded,
    /// Without errors, and not what runs (its commit is not released, or not yet).
    Clean,
    /// Of a newer version, accepted by a person (decision 5): in force once the release asked for
    /// it runs.
    Accepted,
    /// It has errors: its commit is not released.
    Errors,
    /// A newer version than this reader knows: its commit is not released until a person accepts
    /// it.
    Ignored,
}

impl State {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InForce => "in_force",
            Self::Superseded => "superseded",
            Self::Clean => "clean",
            Self::Accepted => "accepted",
            Self::Errors => "errors",
            Self::Ignored => "ignored",
        }
    }

    fn of(text: &str) -> Result<Self, OneError> {
        Ok(match text {
            "in_force" => Self::InForce,
            "superseded" => Self::Superseded,
            "clean" => Self::Clean,
            "accepted" => Self::Accepted,
            "errors" => Self::Errors,
            "ignored" => Self::Ignored,
            other => return Err(OneError::internal(format!("a document in state {other}"))),
        })
    }

    /// Whether what runs may be its commit: it has no errors, and it needs no person or a person
    /// accepted it.
    pub(crate) const fn releases(self) -> bool {
        matches!(
            self,
            Self::InForce | Self::Superseded | Self::Clean | Self::Accepted
        )
    }
}

/// Which document: a resource's file at a commit, first pushed to `git_ref` (`""`: a deploy that
/// named the commit only).
#[derive(Debug, Clone)]
pub(crate) struct Key<'a> {
    pub(crate) workspace: WorkspaceId,
    pub(crate) resource: &'a str,
    pub(crate) git_ref: &'a str,
    pub(crate) commit: &'a str,
    pub(crate) path: &'a str,
}

/// What was read.
#[derive(Debug, Clone)]
pub(crate) struct Found {
    pub(crate) hash: String,
    /// 0: the text states no version.
    pub(crate) version: u32,
    pub(crate) state: State,
    pub(crate) issues: Value,
}

/// What is stored for `key`, if it was read.
///
/// # Errors
/// Storage failures.
pub(crate) async fn stored(pool: &PgPool, key: &Key<'_>) -> Result<Option<Found>, OneError> {
    let row = sqlx::query(
        "SELECT hash, spec_version, state, issues FROM p_app_document.documents
          WHERE resource_id = $1 AND commit_sha = $2 AND path = $3",
    )
    .bind(key.resource)
    .bind(key.commit)
    .bind(key.path)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok(Found {
            hash: r.try_get("hash").map_err(pg)?,
            version: u32::try_from(r.try_get::<i32, _>("spec_version").map_err(pg)?).unwrap_or(0),
            state: State::of(&r.try_get::<String, _>("state").map_err(pg)?)?,
            issues: r.try_get("issues").map_err(pg)?,
        })
    })
    .transpose()
}

/// Whether `resource` has a document in force.
///
/// # Errors
/// Storage failures.
pub(crate) async fn any_in_force(pool: &PgPool, resource: &str) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_app_document.documents
                         WHERE resource_id = $1 AND state = 'in_force')",
    )
    .bind(resource)
    .fetch_one(pool)
    .await
    .map_err(pg)
}

/// Serialises the writers of `resource`'s documents until the transaction ends.
async fn lock(conn: &mut PgConnection, resource: &str) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('p_app_document:' || $1))")
        .bind(resource)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Stores `found` for `key` with `events`, once: `None` when another reader stored it first
/// (what it stored stands). Nothing comes in force here; the oldest rows past [`KEEP`] go.
///
/// # Errors
/// Storage failures.
pub(crate) async fn put(
    pool: &PgPool,
    key: &Key<'_>,
    found: &Found,
    events: &[PendingEvent],
) -> Result<Option<State>, OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    lock(&mut tx, key.resource).await?;
    let stored = sqlx::query(
        "INSERT INTO p_app_document.documents
                (resource_id, commit_sha, path, ref, workspace_id, hash, spec_version, state, issues)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (resource_id, commit_sha, path) DO NOTHING",
    )
    .bind(key.resource)
    .bind(key.commit)
    .bind(key.path)
    .bind(key.git_ref)
    .bind(key.workspace.to_string())
    .bind(&found.hash)
    .bind(i32::try_from(found.version).unwrap_or(i32::MAX))
    .bind(found.state.as_str())
    .bind(&found.issues)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    if stored.rows_affected() == 0 {
        return Ok(None);
    }
    sqlx::query(
        "DELETE FROM p_app_document.documents
          WHERE resource_id = $1 AND state <> 'in_force'
            AND read_at < (SELECT read_at FROM p_app_document.documents
                            WHERE resource_id = $1
                            ORDER BY read_at DESC OFFSET $2 LIMIT 1)",
    )
    .bind(key.resource)
    .bind(KEEP - 1)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    for event in events {
        OutboxWriter::append(&mut tx, event)
            .await
            .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(Some(found.state))
}

/// `push` is a push of `commit`: its row keeps the newest one (event ids sort by the time they
/// were written), its place among the resource's pushes.
///
/// # Errors
/// Storage failures.
pub(crate) async fn pushed(
    pool: &PgPool,
    resource: &str,
    commit: &str,
    path: &str,
    push: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_app_document.documents SET pushed_by = $4
          WHERE resource_id = $1 AND commit_sha = $2 AND path = $3
            AND (pushed_by IS NULL OR pushed_by COLLATE \"C\" < $4)",
    )
    .bind(resource)
    .bind(commit)
    .bind(path)
    .bind(push)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A person accepts the document of `commit` that waits (state `ignored`, decision 5): it is
/// `accepted`, with `event`, and comes in force when the release asked for it runs. The ref it was
/// pushed to, and whether it is accepted now. Safe to ask again: a document accepted before (in
/// force or superseded since, or its release not run yet) stays as it is (`false`), so that its
/// release is asked for again under the same key.
///
/// # Errors
/// [`OneError::NotFound`] when `resource` has no such document in `workspace`;
/// [`OneError::Conflict`] when the document in force is of a later push (accepting this one would
/// take the app back to an older commit), or when a document is in force and this commit was never
/// pushed (only a deploy named it), so nothing says it is not older; storage failures.
pub(crate) async fn accept(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: &str,
    commit: &str,
    path: &str,
    event: impl FnOnce(&str) -> PendingEvent,
) -> Result<(String, bool), OneError> {
    // A document of a newer version leaves `ignored` only by an accept.
    let newer = json!([{ "code": AppIssueCode::NewerVersionNotEffective.as_str() }]);
    let mut tx = pool.begin().await.map_err(pg)?;
    lock(&mut tx, resource).await?;
    let row = sqlx::query(
        "SELECT ref, state, pushed_by FROM p_app_document.documents
          WHERE workspace_id = $1 AND resource_id = $2 AND commit_sha = $3 AND path = $4
            AND (state = 'ignored' OR (state IN ('accepted', 'in_force', 'superseded')
                                       AND issues @> $5))",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(commit)
    .bind(path)
    .bind(&newer)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Err(OneError::not_found(
            "a document of this commit that waits to be accepted",
        ));
    };
    let git_ref: String = row.try_get("ref").map_err(pg)?;
    let state = State::of(&row.try_get::<String, _>("state").map_err(pg)?)?;
    if state == State::InForce {
        return Ok((git_ref, false));
    }
    // Never back: the document in force of a later push wins over the one that waits, and one
    // of a commit never pushed (only a deploy named it) has no place to compare: any document in
    // force wins over it.
    let pushed_by: Option<String> = row.try_get("pushed_by").map_err(pg)?;
    let later: Option<String> = sqlx::query_scalar(
        "SELECT commit_sha FROM p_app_document.documents
          WHERE resource_id = $1 AND state = 'in_force' AND commit_sha <> $2
            AND ($3::text IS NULL OR pushed_by COLLATE \"C\" > $3)",
    )
    .bind(resource)
    .bind(commit)
    .bind(&pushed_by)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    if let Some(later) = later {
        let short: String = later.chars().take(7).collect();
        return Err(OneError::Conflict(if pushed_by.is_some() {
            format!(
                "a later push is in force ({short}): accepting this commit would take the app back to an older one"
            )
        } else {
            format!(
                "a document is in force ({short}) and this commit was never pushed, so nothing says it is newer: push the commit first"
            )
        }));
    }
    if state != State::Ignored {
        return Ok((git_ref, false));
    }
    sqlx::query(
        "UPDATE p_app_document.documents SET state = 'accepted'
          WHERE resource_id = $1 AND commit_sha = $2 AND path = $3 AND state = 'ignored'",
    )
    .bind(resource)
    .bind(commit)
    .bind(path)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    OutboxWriter::append(&mut tx, &event(&git_ref))
        .await
        .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok((git_ref, true))
}

/// A document put in force: the ref, hash and version it says it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Followed {
    pub(crate) git_ref: String,
    pub(crate) hash: String,
    pub(crate) version: u32,
}

/// `resource` runs a release built from `commit` now (`None`: from no commit), as the release
/// event at `seq` in its topic says (decision 6): that commit's stored document comes in force and
/// the one before it is superseded; a commit with no document, or one with errors or of a newer
/// version, leaves nothing in force. The word of a release older than the one followed last
/// changes nothing (`Ok(None)`), so the store says what runs whatever order the words come in:
/// every word followed records its `seq`, one that puts nothing in force too.
/// `event` says a document came in force. What is in force after, if anything.
///
/// # Errors
/// Storage failures.
pub(crate) async fn follow(
    pool: &PgPool,
    resource: &str,
    commit: Option<&str>,
    path: &str,
    seq: i64,
    event: impl FnOnce(&Followed) -> PendingEvent,
) -> Result<Option<State>, OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    lock(&mut tx, resource).await?;
    let last: Option<i64> =
        sqlx::query_scalar("SELECT seq FROM p_app_document.followed WHERE resource_id = $1")
            .bind(resource)
            .fetch_optional(&mut *tx)
            .await
            .map_err(pg)?;
    if last.is_some_and(|last| last >= seq) {
        return Ok(None);
    }
    sqlx::query(
        "INSERT INTO p_app_document.followed (resource_id, seq) VALUES ($1, $2)
         ON CONFLICT (resource_id) DO UPDATE SET seq = EXCLUDED.seq",
    )
    .bind(resource)
    .bind(seq)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let row = match commit {
        Some(commit) => sqlx::query(
            "SELECT ref, hash, spec_version, state FROM p_app_document.documents
              WHERE resource_id = $1 AND commit_sha = $2 AND path = $3",
        )
        .bind(resource)
        .bind(commit)
        .bind(path)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?,
        None => None,
    };
    let state = row
        .as_ref()
        .map(|r| State::of(&r.try_get::<String, _>("state").map_err(pg)?))
        .transpose()?;
    sqlx::query(
        "UPDATE p_app_document.documents SET state = 'superseded'
          WHERE resource_id = $1 AND state = 'in_force'
            AND NOT (commit_sha IS NOT DISTINCT FROM $2 AND path = $3)",
    )
    .bind(resource)
    .bind(commit)
    .bind(path)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let now = match (row, state) {
        (Some(r), Some(state)) if state.releases() => {
            sqlx::query(
                "UPDATE p_app_document.documents SET state = 'in_force'
                  WHERE resource_id = $1 AND commit_sha = $2 AND path = $3",
            )
            .bind(resource)
            .bind(commit)
            .bind(path)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
            if state != State::InForce {
                let followed = Followed {
                    git_ref: r.try_get("ref").map_err(pg)?,
                    hash: r.try_get("hash").map_err(pg)?,
                    version: u32::try_from(r.try_get::<i32, _>("spec_version").map_err(pg)?)
                        .unwrap_or(0),
                };
                OutboxWriter::append(&mut tx, &event(&followed))
                    .await
                    .map_err(OneError::from)?;
            }
            Some(State::InForce)
        }
        _ => None,
    };
    tx.commit().await.map_err(pg)?;
    Ok(now)
}

/// The newest rows of `resource` in `workspace`, at most `limit`, newest first.
///
/// # Errors
/// Storage failures.
pub(crate) async fn newest(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: &str,
    limit: i64,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(
        "SELECT ref, commit_sha, path, hash, spec_version, state, issues,
                to_char(read_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS read_at
           FROM p_app_document.documents
          WHERE workspace_id = $1 AND resource_id = $2
          ORDER BY (state = 'in_force') DESC, documents.read_at DESC, commit_sha LIMIT $3",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(serde_json::json!({
                "ref": r.try_get::<String, _>("ref").map_err(pg)?,
                "commit": r.try_get::<String, _>("commit_sha").map_err(pg)?,
                "path": r.try_get::<String, _>("path").map_err(pg)?,
                "hash": r.try_get::<String, _>("hash").map_err(pg)?,
                "spec_version": r.try_get::<i32, _>("spec_version").map_err(pg)?,
                "state": r.try_get::<String, _>("state").map_err(pg)?,
                "issues": r.try_get::<Value, _>("issues").map_err(pg)?,
                "read_at": r.try_get::<String, _>("read_at").map_err(pg)?,
            }))
        })
        .collect()
}
