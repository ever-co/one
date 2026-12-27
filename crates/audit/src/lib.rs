//! `ever-one-audit` — the append-only audit log.
//!
//! An entry is written **in the caller's transaction**, so an audited change and its audit row
//! commit together or not at all. Each entry records who (the [`Principal`] — the assistant is
//! recorded as itself, on behalf of an account), what, when, in which workspace, why, and how to
//! undo it where an inverse action exists (rule R133).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use ever_one_core::{Principal, WorkspaceId, ordered_ulid};
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use ulid::Ulid;

/// The audit log's migrations (they live in the `core` set's bookkeeping under schema `audit`).
pub const MIGRATIONS: &[ever_one_plugin_api::Migration] = &[
    ever_one_plugin_api::Migration {
        version: 20_261_020_000_300,
        name: "audit_log",
        sql: include_str!("../migrations/20261020000300_audit_log.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_025_500_000,
        name: "append_only",
        sql: include_str!("../migrations/20261025500000_append_only.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_114_100_000,
        name: "audit_scope",
        sql: include_str!("../migrations/20261114100000_audit_scope.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_116_120_200,
        name: "audit_support_grant_id",
        sql: include_str!("../migrations/20261116120200_audit_support_grant_id.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_117_100_000,
        name: "audit_source",
        sql: include_str!("../migrations/20261117100000_audit_source.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_122_100_000,
        name: "audit_request",
        sql: include_str!("../migrations/20261122100000_audit_request.sql"),
    },
];

/// The audit log's migration set.
#[must_use]
pub const fn migration_set() -> ever_one_plugin_api::MigrationSet {
    ever_one_plugin_api::MigrationSet {
        schema: "core",
        migrations: MIGRATIONS,
    }
}

/// One audit entry, as written.
#[derive(Debug, Clone, Serialize)]
pub struct Entry<'a> {
    /// The workspace acted in, if any.
    pub workspace: Option<WorkspaceId>,
    /// Who acted.
    pub actor: &'a Principal,
    /// `{plugin}.{verb}`.
    pub action: &'a str,
    /// What was acted on.
    pub target: Option<String>,
    /// Why, when known.
    pub reason: Option<String>,
    /// The inverse action, when one exists.
    pub undo: Option<serde_json::Value>,
    /// Facts about the change.
    pub data: serde_json::Value,
    /// The scope the change acted in (spec 044 / H23). Unset, the object the running action was
    /// checked on fills it ([`ever_one_plugin_api::actions::acting_on`]). Written to its own
    /// columns, so not part of the entry's serialized form.
    #[serde(skip)]
    pub scope: Option<ever_one_core::AccessScope>,
    /// The surface the change came through (spec 044 / H23 decision 22). Unset, the actor's kind
    /// decides ([`source_of`]). Written to its own column.
    #[serde(skip)]
    pub source: Option<&'a str>,
}

/// The surfaces an entry may name (spec 044 / H23 decision 22).
pub const SOURCES: [&str; 9] = [
    "console",
    "api",
    "cli",
    "mcp",
    "assistant",
    "webhook",
    "platform",
    "system",
    "schedule",
];

/// The surface an actor's change came through when its writer names none: a browser session is
/// the console, a key the API, the assistant itself, a workflow run unattended work started by
/// its trigger (`schedule`), the platform `system`.
#[must_use]
pub const fn source_of(actor: &Principal) -> &'static str {
    match actor {
        Principal::Account { .. } | Principal::WorkspaceSession { .. } => "console",
        Principal::Assistant { .. } => "assistant",
        Principal::Workflow { .. } => "schedule",
        Principal::System => "system",
        // A key, an anonymous call, and any kind of actor added later.
        _ => "api",
    }
}

impl<'a> Entry<'a> {
    /// A minimal entry.
    #[must_use]
    pub fn new(actor: &'a Principal, action: &'a str) -> Self {
        Self {
            workspace: None,
            actor,
            action,
            target: None,
            reason: None,
            undo: None,
            data: serde_json::json!({}),
            scope: None,
            source: None,
        }
    }

    /// Names the surface the change came through (one of [`SOURCES`]).
    #[must_use]
    pub const fn source(mut self, source: &'a str) -> Self {
        self.source = Some(source);
        self
    }

    /// Sets the scope the change acted in.
    #[must_use]
    pub fn scoped(mut self, scope: ever_one_core::AccessScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Sets the workspace.
    #[must_use]
    pub const fn in_workspace(mut self, workspace: WorkspaceId) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Sets the target.
    #[must_use]
    pub fn target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    /// Sets the reason.
    #[must_use]
    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// Sets the undo descriptor.
    #[must_use]
    pub fn undo(mut self, undo: serde_json::Value) -> Self {
        self.undo = Some(undo);
        self
    }

    /// Sets the facts.
    #[must_use]
    pub fn data(mut self, data: serde_json::Value) -> Self {
        self.data = data;
        self
    }
}

/// The facts an entry stores: `entry.data`, plus, when a workflow run acted (spec 082 / H61), its
/// provenance under `flow` (`{ "workflow", "run", "step" }`) unless the data already has a `flow`.
#[must_use]
pub fn stored_data(entry: &Entry<'_>) -> serde_json::Value {
    let mut data = entry.data.clone();
    if let Some(flow) = entry.actor.flow_provenance() {
        match &mut data {
            serde_json::Value::Object(map) => {
                map.entry("flow").or_insert(flow);
            }
            serde_json::Value::Null => data = serde_json::json!({ "flow": flow }),
            _ => {}
        }
    }
    data
}

/// Appends an entry inside the caller's transaction; returns its id.
///
/// # Errors
/// [`DbError::Sql`] if the insert fails.
pub async fn record(tx: &mut PgConnection, entry: &Entry<'_>) -> DbResult<Ulid> {
    // Entries are listed by id, and one transaction may write several within a millisecond.
    let id = ordered_ulid();
    let actor = serde_json::to_value(entry.actor).map_err(DbError::sql)?;
    let data = stored_data(entry);
    // Spec 044 / H23: the scope, so a scoped reader sees its rows and a filter finds them.
    let scope = entry
        .scope
        .clone()
        .or_else(ever_one_plugin_api::actions::acting_on)
        .unwrap_or_default();
    // Decision 22: the request the change came with, when a request made it.
    let request = ever_one_plugin_api::request::current();
    let (request_id, client_net) = request.map_or((None, None), |r| (Some(r.id), r.client_net));
    // Spec 044 / H23 decision 25: a staff member acting in a customer's team under a live support
    // grant (they are no member of it) is recorded with the grant's id.
    sqlx::query(
        "INSERT INTO one_audit (id, workspace_id, actor, action, target, reason, undo, data,
                                project_id, environment_id, resource_id, source, request_id,
                                client_net, support_grant_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                 (SELECT g.id FROM one_support_grants g
                   WHERE $2::text IS NOT NULL AND $3->>'kind' = 'account'
                     AND g.workspace_id = $2 AND g.staff_account_id = $3->>'account'
                     AND g.status = 'approved' AND g.expires_at > now()
                   ORDER BY g.expires_at DESC LIMIT 1))",
    )
    .bind(id.to_string())
    .bind(entry.workspace.map(|w| w.to_string()))
    .bind(actor)
    .bind(entry.action)
    .bind(&entry.target)
    .bind(&entry.reason)
    .bind(&entry.undo)
    .bind(&data)
    .bind(scope.project)
    .bind(scope.environment)
    .bind(scope.resource)
    .bind(entry.source.unwrap_or_else(|| source_of(entry.actor)))
    .bind(request_id)
    .bind(client_net)
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    Ok(id)
}

/// A recorded entry, as read back.
#[derive(Debug, Clone, Serialize)]
pub struct Recorded {
    /// Entry id.
    pub id: String,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// Who.
    pub actor: serde_json::Value,
    /// What.
    pub action: String,
    /// On what.
    pub target: Option<String>,
    /// Why.
    pub reason: Option<String>,
    /// How to undo.
    pub undo: Option<serde_json::Value>,
    /// Facts.
    pub data: serde_json::Value,
    /// The project the change acted in (spec 044 / H23).
    pub project_id: Option<String>,
    /// The environment.
    pub environment_id: Option<String>,
    /// The resource.
    pub resource_id: Option<String>,
    /// The surface it came through (decision 22); `None` on entries older than the column.
    pub source: Option<String>,
    /// The support grant a staff member acted under (decision 25).
    pub support_grant_id: Option<String>,
    /// The request the change came with (`req_…`); `None` for jobs, programs and older entries.
    pub request_id: Option<String>,
    /// The caller's network (an IPv4 /24 or IPv6 /48), when the request named an address.
    pub client_net: Option<String>,
}

/// The columns [`recorded`] reads.
pub const RECORDED_COLUMNS: &str = "id, at, actor, action, target, reason, undo, data, project_id, \
     environment_id, resource_id, source, support_grant_id, request_id, client_net";

/// An entry read back from a row of [`RECORDED_COLUMNS`].
///
/// # Errors
/// [`DbError::Sql`] if a column is missing or of another type.
pub fn recorded(row: &sqlx::postgres::PgRow) -> DbResult<Recorded> {
    Ok(Recorded {
        id: row.try_get("id").map_err(DbError::sql)?,
        at: row.try_get("at").map_err(DbError::sql)?,
        actor: row.try_get("actor").map_err(DbError::sql)?,
        action: row.try_get("action").map_err(DbError::sql)?,
        target: row.try_get("target").map_err(DbError::sql)?,
        reason: row.try_get("reason").map_err(DbError::sql)?,
        undo: row.try_get("undo").map_err(DbError::sql)?,
        data: row.try_get("data").map_err(DbError::sql)?,
        project_id: row.try_get("project_id").map_err(DbError::sql)?,
        environment_id: row.try_get("environment_id").map_err(DbError::sql)?,
        resource_id: row.try_get("resource_id").map_err(DbError::sql)?,
        source: row.try_get("source").map_err(DbError::sql)?,
        support_grant_id: row.try_get("support_grant_id").map_err(DbError::sql)?,
        request_id: row.try_get("request_id").map_err(DbError::sql)?,
        client_net: row.try_get("client_net").map_err(DbError::sql)?,
    })
}

/// The newest entries for a workspace, newest first, keyset-paginated by id.
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn list(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    before: Option<&str>,
    limit: i64,
) -> DbResult<Vec<Recorded>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RECORDED_COLUMNS} FROM one_audit
         WHERE workspace_id = $1 AND ($2::text IS NULL OR id < $2)
         ORDER BY id DESC LIMIT $3"
    )))
    .bind(workspace.to_string())
    .bind(before)
    .bind(limit.clamp(1, 200))
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter().map(recorded).collect()
}

#[cfg(test)]
mod tests {
    use super::{Entry, stored_data};
    use ever_one_core::{AccountId, Principal, WorkspaceId};
    use serde_json::json;

    #[test]
    fn an_entry_names_its_surface_or_the_actor_decides() {
        let person = Principal::Account {
            account: AccountId::new(),
            session: ever_one_core::SessionId::new(),
        };
        assert_eq!(super::source_of(&person), "console");
        assert_eq!(super::source_of(&Principal::System), "system");
        assert!(super::SOURCES.contains(&super::source_of(&person)));
        let entry = Entry::new(&person, "x").source("cli");
        assert_eq!(entry.source, Some("cli"));
    }

    #[test]
    fn a_workflow_runs_entries_carry_the_workflow_run_and_step() {
        let run = Principal::Workflow {
            on_behalf_of: AccountId::new(),
            workspace: WorkspaceId::new(),
            workflow: "wfl_1".into(),
            run: "wfr_1".into(),
            step: Some("deploy".into()),
            team_sso: false,
            sign_in_method: None,
            permissions: Vec::new(),
        };
        let entry = Entry::new(&run, "deployments.deploy").data(json!({ "release": "rel_1" }));
        assert_eq!(
            stored_data(&entry),
            json!({ "release": "rel_1",
                    "flow": { "workflow": "wfl_1", "run": "wfr_1", "step": "deploy" } })
        );
        assert_eq!(
            stored_data(&Entry::new(&run, "x").data(serde_json::Value::Null))["flow"]["run"],
            "wfr_1"
        );
        // Control: a person's entry is stored as written.
        let person = Principal::System;
        let entry = Entry::new(&person, "deployments.deploy").data(json!({ "release": "rel_1" }));
        assert_eq!(stored_data(&entry), json!({ "release": "rel_1" }));
    }
}
