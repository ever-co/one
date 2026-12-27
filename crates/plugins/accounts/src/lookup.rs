//! "What is this id" for `acc_`, `asl_` and `aim_` (the global lookup of the resource model), after
//! the plugin's own access check: an id of another workspace, or one the caller may not read, is
//! not found.

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_resources_api::slots::{ObjectRef, ObjectResolver};
use serde_json::{Value, json};
use sqlx::Row;

use crate::store::pg;
use crate::{Deps, ids};

/// The resolver of one prefix.
pub(crate) struct Lookup {
    pub(crate) deps: Deps,
    pub(crate) prefix: &'static str,
}

#[async_trait]
impl ObjectResolver for Lookup {
    async fn resolve(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ObjectRef>, OneError> {
        if !ids::valid(id, self.prefix)
            || self
                .deps
                .tenancy
                .authorize(principal, workspace, "accounts:read")
                .await
                .is_err()
        {
            return Ok(None);
        }
        let (sql, kind) = match self.prefix {
            ids::CONNECTION => (
                "SELECT name, provider AS detail FROM p_accounts.connections
                  WHERE workspace_id = $1 AND id = $2 AND state <> 'pending'",
                "account",
            ),
            ids::SERVER_LINK => (
                "SELECT item_key AS name, state AS detail FROM p_accounts.server_links
                  WHERE workspace_id = $1 AND id = $2",
                "account_server_link",
            ),
            _ => (
                "SELECT coalesce(item_key, file_name, id) AS name, state AS detail
                   FROM p_accounts.imports WHERE workspace_id = $1 AND id = $2",
                "account_import",
            ),
        };
        let row = sqlx::query(sql)
            .bind(workspace.to_string())
            .bind(id)
            .fetch_optional(&self.deps.pool)
            .await
            .map_err(pg)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let name: String = row.try_get("name").map_err(pg)?;
        let detail: String = row.try_get("detail").map_err(pg)?;
        let path = match self.prefix {
            ids::CONNECTION => format!("/accounts/{id}"),
            ids::IMPORT => format!("/accounts/imports/{id}"),
            _ => format!("/accounts/adoptions/{id}"),
        };
        Ok(Some(ObjectRef {
            id: id.to_owned(),
            kind: kind.to_owned(),
            name,
            project_id: None,
            path,
            extra: if detail.is_empty() {
                Value::Null
            } else {
                json!({ "detail": detail })
            },
        }))
    }
}
