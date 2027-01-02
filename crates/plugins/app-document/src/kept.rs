//! `p_app_document.inline`: the App document of an app without a repository, kept in One with
//! every version (spec 089 / H68 decision 29). Its first version comes from an accepted draft
//! (decision 31); the same writer changes it ([`crate::write`]): a version is the "commit" a
//! change is made on, and the next version is written once, with its entry in the audit log. The
//! versions go when their resource is purged ([`erase`]).

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_db::PgPool;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};

use crate::store::pg;
use crate::write::{Proposed, Repository};

/// The newest version of `resource`'s document, with its text.
pub(crate) async fn latest(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<Option<(i32, String)>, OneError> {
    let row = sqlx::query(
        "SELECT version, body FROM p_app_document.inline
          WHERE workspace_id = $1 AND resource_id = $2 ORDER BY version DESC LIMIT 1",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.map(|r| -> Result<(i32, String), OneError> {
        Ok((
            r.try_get::<i32, _>("version").map_err(pg)?,
            r.try_get::<String, _>("body").map_err(pg)?,
        ))
    })
    .transpose()
}

/// The text of `version`, when it was written.
pub(crate) async fn text_of(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: &str,
    version: i32,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar::<_, String>(
        "SELECT body FROM p_app_document.inline
          WHERE workspace_id = $1 AND resource_id = $2 AND version = $3",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(version)
    .fetch_optional(pool)
    .await
    .map_err(pg)
}

/// Writes `version` of the document; `false` when someone wrote that version first.
pub(crate) async fn add(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    resource: &str,
    version: i32,
    body: &str,
    author: &str,
) -> Result<bool, OneError> {
    let hash = ever_one_app_document::read(body).hash;
    let done = sqlx::query(
        "INSERT INTO p_app_document.inline (workspace_id, resource_id, version, body, hash, author)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (workspace_id, resource_id, version) DO NOTHING",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(version)
    .bind(body)
    .bind(&hash)
    .bind(author)
    .execute(tx)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Deletes every version of `resource`'s document: the resource is purged.
pub(crate) async fn erase(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_app_document.inline WHERE workspace_id = $1 AND resource_id = $2")
        .bind(workspace.to_string())
        .bind(resource)
        .execute(pool)
        .await
        .map_err(pg)?;
    Ok(())
}

/// The newest `limit` versions, without their text: the history the page shows.
pub(crate) async fn history(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: &str,
    limit: i64,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(
        "SELECT version, hash, author,
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS created_at
           FROM p_app_document.inline
          WHERE workspace_id = $1 AND resource_id = $2
          ORDER BY version DESC LIMIT $3",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(json!({
                "version": r.try_get::<i32, _>("version").map_err(pg)?,
                "hash": r.try_get::<String, _>("hash").map_err(pg)?,
                "author": r.try_get::<String, _>("author").map_err(pg)?,
                "created_at": r.try_get::<String, _>("created_at").map_err(pg)?,
            }))
        })
        .collect()
}

/// The document One keeps for `resource`, as the writer writes it: its versions are the commits,
/// one after the other.
pub(crate) struct Kept<'a> {
    pub(crate) pool: &'a PgPool,
    pub(crate) workspace: WorkspaceId,
    pub(crate) resource: &'a str,
    /// Who writes the next version.
    pub(crate) principal: &'a Principal,
    /// What its entry in the audit log says of the change: its path, never its value.
    pub(crate) entry: Value,
}

const NO_PULL_REQUEST: &str =
    "a document kept in One takes no pull request: its change is its next version";

#[async_trait]
impl Repository for Kept<'_> {
    async fn head(&self) -> Result<String, OneError> {
        latest(self.pool, self.workspace, self.resource)
            .await?
            .map(|(version, _)| version.to_string())
            .ok_or_else(|| {
                OneError::not_found(
                    "an App document for this resource: it has no repository, and no draft was accepted to keep in One",
                )
            })
    }

    async fn text_at(&self, at: &str) -> Result<Option<String>, OneError> {
        let Ok(version) = at.parse::<i32>() else {
            return Ok(None);
        };
        text_of(self.pool, self.workspace, self.resource, version).await
    }

    async fn commit(&self, parent: &str, text: &str, _message: &str) -> Result<String, OneError> {
        let version = parent
            .parse::<i32>()
            .ok()
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| OneError::invalid(format!("`{parent}` is not a version")))?;
        let author = self
            .principal
            .account()
            .map_or_else(|| "Ever One".to_owned(), |account| account.to_string());
        // The version and its entry in the audit log are written together, or neither is.
        let mut tx = self.pool.begin().await.map_err(pg)?;
        if !add(
            &mut tx,
            self.workspace,
            self.resource,
            version,
            text,
            &author,
        )
        .await?
        {
            return Err(OneError::conflict(format!(
                "version {version} was written meanwhile"
            )));
        }
        let mut entry = self.entry.clone();
        entry["state"] = json!("kept");
        entry["version"] = json!(version);
        entry["based_on"] = json!(version - 1);
        crate::actions::written(
            &mut tx,
            self.principal,
            self.workspace,
            self.resource,
            entry,
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        Ok(version.to_string())
    }

    async fn create_branch(&self, _name: &str, _parent: &str) -> Result<(), OneError> {
        Err(OneError::invalid(NO_PULL_REQUEST))
    }

    async fn propose(
        &self,
        _name: &str,
        _parent: &str,
        _text: &str,
        _message: &str,
    ) -> Result<Proposed, OneError> {
        Err(OneError::invalid(NO_PULL_REQUEST))
    }
}
