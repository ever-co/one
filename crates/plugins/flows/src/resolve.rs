//! "What is this id" for the plugin's ids (`wfl_`, `wfr_`, `wfh_`, `wft_`), for the global lookup
//! (`ObjectResolvers`): answered only to someone who may read the workspace's workflows, and only
//! for the workspace asked about.

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_resources_api::slots::{ObjectRef, ObjectResolver};
use serde_json::Value;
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
                .authorize(principal, workspace, "flows:read")
                .await
                .is_err()
        {
            return Ok(None);
        }
        let ws = workspace.to_string();
        let mut conn = self.deps.pool.acquire().await.map_err(pg)?;
        let row = match self.prefix {
            ids::WORKFLOW => sqlx::query(
                "SELECT id AS workflow, name, project_id FROM p_flows.workflows
                  WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
            ),
            ids::RUN => sqlx::query(
                "SELECT w.id AS workflow, w.name || ' run' AS name, w.project_id FROM p_flows.runs r
                   JOIN p_flows.workflows w ON w.id = r.workflow_id
                  WHERE r.id = $1 AND r.workspace_id = $2 AND w.workspace_id = $2",
            ),
            ids::HOOK => sqlx::query(
                "SELECT w.id AS workflow, w.name || ' webhook' AS name, w.project_id FROM p_flows.hooks h
                   JOIN p_flows.workflows w ON w.id = h.workflow_id
                  WHERE h.id = $1 AND h.workspace_id = $2 AND w.workspace_id = $2
                    AND w.deleted_at IS NULL",
            ),
            _ => sqlx::query(
                "SELECT NULL::text AS workflow, name, NULL::text AS project_id FROM p_flows.templates
                  WHERE id = $1 AND workspace_id = $2",
            ),
        }
        .bind(id)
        .bind(&ws)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let workflow: Option<String> = row.try_get("workflow").map_err(pg)?;
        let (kind, path) = match (self.prefix, &workflow) {
            (ids::WORKFLOW, _) => ("workflow", format!("/flows/{id}")),
            (ids::RUN, Some(wf)) => ("workflow_run", format!("/flows/{wf}/runs/{id}")),
            (ids::HOOK, Some(wf)) => ("workflow_hook", format!("/flows/{wf}")),
            _ => ("workflow_template", "/flows/new".to_owned()),
        };
        Ok(Some(ObjectRef {
            id: id.to_owned(),
            kind: kind.to_owned(),
            name: row.try_get("name").map_err(pg)?,
            project_id: row.try_get("project_id").map_err(pg)?,
            path,
            extra: Value::Null,
        }))
    }
}
