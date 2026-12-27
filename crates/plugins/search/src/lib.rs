//! `search` — cross-entity search for `/search?q=` and the command palette (spec 005 decision 1;
//! rules R11, R70, R74).
//!
//! - **Index:** `p_search.documents`, one row per searchable thing per workspace, kept current by
//!   an outbox consumer (`project.*`, `member.*`, `domain.*`, `deployment.*`) and re-synced on a
//!   schedule. Only platform metadata is indexed — never repository content (constitution III).
//! - **Query:** prefix full-text (`simple` configuration) ranked by `ts_rank_cd`, with a substring
//!   fallback for slugs; results are filtered by the permission each document needs, in the
//!   person's workspace (and an API key's scopes). Actions the person may run are matched too.
//! - `q` is trimmed and capped at 256 characters; results are clamped (R74).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{ApiResult, HttpSurface, SignedIn};
use ever_one_plugin_api::{
    ActionRegistry, Capability, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet,
    Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration,
    Schedule,
};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("search"),
    name: "Search",
    version: "0.1.0",
    description: "Cross-entity search (Postgres full text) for /search and the command palette.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_024_100_000,
        name: "search",
        sql: include_str!("../migrations/20261024100000_search.sql"),
    },
    Migration {
        version: 20_261_025_400_000,
        name: "hidden",
        sql: include_str!("../migrations/20261025400000_hidden.sql"),
    },
];

const REINDEX_JOB: &str = "search.reindex";
/// The longest query accepted.
pub const MAX_QUERY: usize = 256;

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    actions: ActionRegistry,
    /// Re-syncs at once: each holds its lock's connection and reads through another, so an
    /// unbounded number could drain the pool.
    syncs: Arc<tokio::sync::Semaphore>,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// A trimmed, capped query (`None` when blank).
#[must_use]
pub fn normalize(q: &str) -> Option<String> {
    let q: String = q.trim().chars().take(MAX_QUERY).collect();
    (!q.is_empty()).then_some(q)
}

/// A prefix `tsquery` over the query's words (`acme web` → `acme:* & web:*`); `None` without words.
#[must_use]
pub fn prefix_query(q: &str) -> Option<String> {
    let words: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(8)
        .map(|w| format!("{}:*", w.to_lowercase()))
        .collect();
    (!words.is_empty()).then(|| words.join(" & "))
}

fn like(q: &str) -> String {
    let q = q.to_lowercase();
    format!(
        "%{}%",
        q.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

// ── indexing ────────────────────────────────────────────────────────────────

struct Doc<'a> {
    kind: &'a str,
    ref_id: &'a str,
    project_id: Option<&'a str>,
    title: &'a str,
    subtitle: &'a str,
    href: &'a str,
    permission: &'a str,
}

async fn upsert(conn: &mut sqlx::PgConnection, ws: &str, d: &Doc<'_>) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_search.documents
             (workspace_id, kind, ref_id, project_id, title, subtitle, href, permission)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (workspace_id, kind, ref_id) DO UPDATE SET
             project_id = EXCLUDED.project_id, title = EXCLUDED.title,
             subtitle = EXCLUDED.subtitle, href = EXCLUDED.href,
             permission = EXCLUDED.permission, updated_at = now()",
    )
    .bind(ws)
    .bind(d.kind)
    .bind(d.ref_id)
    .bind(d.project_id)
    .bind(d.title)
    .bind(d.subtitle)
    .bind(d.href)
    .bind(d.permission)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

fn project_doc(p: &ProjectRef) -> (String, String) {
    (
        format!("{} · {}/{}", p.slug, p.owner, p.repo),
        format!("/projects/{}", p.slug),
    )
}

/// Serialises a workspace's re-syncs of one kind: each reads after the previous one committed, so
/// an older read never overwrites a newer one.
async fn sync_lock(tx: &mut sqlx::PgConnection, ws: &str, kind: &str) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('search:' || $1 || ':' || $2))")
        .bind(kind)
        .bind(ws)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Re-syncs a workspace's projects (renames, archive, delete all converge). A deleted project
/// leaves the index with everything filed under it (deployments, domains); an archived one is
/// hidden with everything under it, and comes back whole when it is unarchived.
async fn sync_projects(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    let _permit = deps.syncs.acquire().await.map_err(OneError::internal)?;
    let ws = workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sync_lock(&mut tx, &ws, "projects").await?;
    let projects = deps.projects.list(workspace).await?;
    let all: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let archived: Vec<String> = projects
        .iter()
        .filter(|p| p.status == "archived")
        .map(|p| p.id.clone())
        .collect();
    let live: Vec<&ProjectRef> = projects.iter().filter(|p| p.status != "archived").collect();
    sqlx::query(
        "DELETE FROM p_search.documents
          WHERE workspace_id = $1
            AND ((kind = 'project' AND NOT (ref_id = ANY($2)))
                 OR (project_id IS NOT NULL AND NOT (project_id = ANY($2))))",
    )
    .bind(&ws)
    .bind(&all)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query(
        "UPDATE p_search.documents SET hidden = (project_id = ANY($2))
          WHERE workspace_id = $1 AND project_id IS NOT NULL
            AND hidden IS DISTINCT FROM (project_id = ANY($2))",
    )
    .bind(&ws)
    .bind(&archived)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    for p in live {
        let (subtitle, href) = project_doc(p);
        upsert(
            &mut tx,
            &ws,
            &Doc {
                kind: "project",
                ref_id: &p.id,
                project_id: Some(&p.id),
                title: &p.name,
                subtitle: &subtitle,
                href: &href,
                permission: "projects:read",
            },
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// Re-syncs a workspace's members from the core tables.
async fn sync_members(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    let _permit = deps.syncs.acquire().await.map_err(OneError::internal)?;
    let ws = workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sync_lock(&mut tx, &ws, "members").await?;
    let rows = sqlx::query(
        "SELECT m.account_id, m.role, a.name,
                (SELECT email FROM one_emails e WHERE e.account_id = a.id AND e.is_primary LIMIT 1)
                    AS email
           FROM one_memberships m JOIN one_accounts a ON a.id = m.account_id
          WHERE m.workspace_id = $1 AND a.deleted_at IS NULL",
    )
    .bind(&ws)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query("DELETE FROM p_search.documents WHERE workspace_id = $1 AND kind = 'member'")
        .bind(&ws)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    for r in rows {
        let account: String = r.try_get("account_id").map_err(pg)?;
        let role: String = r.try_get("role").map_err(pg)?;
        let name: String = r.try_get("name").map_err(pg)?;
        let email: Option<String> = r.try_get("email").map_err(pg)?;
        let email = email.unwrap_or_default();
        let title = if name.is_empty() { email.clone() } else { name };
        let subtitle = format!("{email} · {role}");
        upsert(
            &mut tx,
            &ws,
            &Doc {
                kind: "member",
                ref_id: &account,
                project_id: None,
                title: &title,
                subtitle: &subtitle,
                href: "/settings/team",
                permission: "teams:read",
            },
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "one dispatch over the indexed event types reads better whole"
)]
async fn index_event(deps: &Deps, event: &Event) -> Result<(), OneError> {
    let Some(workspace) = event
        .topic
        .split(':')
        .nth(1)
        .and_then(|w| w.parse::<WorkspaceId>().ok())
    else {
        return Ok(());
    };
    let ws = workspace.to_string();
    let d = &event.data;
    let text = |k: &str| {
        d.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match event.event_type.as_str() {
        "project.created" | "project.updated" | "project.deleted" => {
            sync_projects(deps, workspace).await?;
            if event.event_type.as_str() == "project.deleted" {
                sqlx::query(
                    "DELETE FROM p_search.documents WHERE workspace_id = $1 AND project_id = $2",
                )
                .bind(&ws)
                .bind(text("id"))
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
            }
        }
        "team.created" | "member.joined" | "member.role_changed" | "member.removed" => {
            sync_members(deps, workspace).await?;
        }
        "domain.added" | "domain.attached" | "domain.detached" | "domain.verified" => {
            let name = text("name");
            if name.is_empty() {
                return Ok(());
            }
            // A detached domain belongs to no project any more.
            let detached = event.event_type.as_str() == "domain.detached";
            let project = if detached {
                String::new()
            } else {
                text("project")
            };
            let project_id = if detached {
                None
            } else {
                d.get("project_id").and_then(Value::as_str)
            };
            let subtitle = if project.is_empty() {
                "custom domain".to_owned()
            } else {
                format!("custom domain · {project}")
            };
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            upsert(
                &mut conn,
                &ws,
                &Doc {
                    kind: "domain",
                    ref_id: &name,
                    project_id,
                    title: &name,
                    subtitle: &subtitle,
                    href: "/domains",
                    permission: "domains:read",
                },
            )
            .await?;
        }
        "domain.removed" => {
            sqlx::query(
                "DELETE FROM p_search.documents
                  WHERE workspace_id = $1 AND kind = 'domain' AND ref_id = $2",
            )
            .bind(&ws)
            .bind(text("name"))
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
        }
        "deployment.created" | "deployment.updated" => {
            let (id, project_id) = (text("id"), text("project_id"));
            if id.is_empty() {
                return Ok(());
            }
            let Some(project) = deps.projects.by_id(&project_id).await.ok() else {
                return Ok(());
            };
            let title = format!("{} · {}", project.name, text("env"));
            let status = text("status");
            let subtitle = format!(
                "deployment {} · {}",
                id.get(..12).unwrap_or(&id),
                if status.is_empty() {
                    "created"
                } else {
                    &status
                }
            );
            let href = format!("/projects/{}/deployments", project.slug);
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            upsert(
                &mut conn,
                &ws,
                &Doc {
                    kind: "deployment",
                    ref_id: &id,
                    project_id: Some(&project_id),
                    title: &title,
                    subtitle: &subtitle,
                    href: &href,
                    permission: "deployments:read",
                },
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}

struct Indexer(Deps);

/// The events the index follows.
const INDEXED: [&str; 14] = [
    "project.created",
    "project.updated",
    "project.deleted",
    "team.created",
    "member.joined",
    "member.role_changed",
    "member.removed",
    "domain.added",
    "domain.attached",
    "domain.detached",
    "domain.verified",
    "domain.removed",
    "deployment.created",
    "deployment.updated",
];

#[async_trait]
impl EventConsumer for Indexer {
    fn name(&self) -> &'static str {
        "search.index"
    }

    fn wants(&self, event_type: &str) -> bool {
        INDEXED.contains(&event_type)
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        index_event(&self.0, event).await
    }
}

/// Re-syncs projects and members for every workspace (catches up after downtime or a fresh
/// install with existing data).
struct Reindex(Deps);

#[async_trait]
impl JobHandler for Reindex {
    fn kind(&self) -> &'static str {
        REINDEX_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let workspaces = match sqlx::query("SELECT id FROM one_workspaces WHERE deleted_at IS NULL")
            .fetch_all(&self.0.pool)
            .await
        {
            Ok(rows) => rows,
            Err(e) => return JobOutcome::from(pg(e)),
        };
        // One team's failure never stops the pass for the others.
        let mut failed = 0usize;
        for r in workspaces {
            let Some(ws) = r
                .try_get::<String, _>("id")
                .ok()
                .and_then(|w| w.parse::<WorkspaceId>().ok())
            else {
                continue;
            };
            for result in [
                sync_projects(&self.0, ws).await,
                sync_members(&self.0, ws).await,
            ] {
                if let Err(e) = result {
                    failed += 1;
                    tracing::warn!(workspace = %ws, error = %e, "search: re-sync failed");
                }
            }
        }
        if failed == 0 {
            JobOutcome::Done
        } else {
            JobOutcome::Retry(format!("{failed} re-syncs failed"))
        }
    }
}

// ── querying ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: Option<String>,
    limit: Option<i64>,
}

/// What the person may read here: the same rules as every other surface (membership, the team's
/// SSO requirement, an API key's scopes).
async fn granted(
    deps: &Deps,
    signed_in: &SignedIn,
) -> Result<(WorkspaceId, BTreeSet<String>), OneError> {
    let workspace = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal).await?;
    let perms = deps
        .tenancy
        .effective_permissions(&signed_in.principal, workspace)
        .await?
        .unwrap_or_default();
    Ok((workspace, perms))
}

async fn search(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Value>> {
    let Some(q) = query.q.as_deref().and_then(normalize) else {
        return Ok(Json(json!({ "q": "", "results": [] })));
    };
    let limit = query.limit.unwrap_or(20).clamp(1, 50);
    let (workspace, perms) = granted(&deps, &signed_in).await?;
    let perms_vec: Vec<String> = perms.iter().cloned().collect();
    let rows = sqlx::query(
        "SELECT kind, ref_id, title, subtitle, href,
                CASE WHEN $3::text IS NULL THEN 0
                     ELSE ts_rank_cd(tsv, to_tsquery('simple', $3)) END AS rank
           FROM p_search.documents
          WHERE workspace_id = $1 AND permission = ANY($2) AND NOT hidden
            AND (($3::text IS NOT NULL AND tsv @@ to_tsquery('simple', $3))
                 OR lower(title) LIKE $4 OR lower(subtitle) LIKE $4)
          ORDER BY rank DESC, updated_at DESC
          LIMIT $5",
    )
    .bind(workspace.to_string())
    .bind(&perms_vec)
    .bind(prefix_query(&q))
    .bind(like(&q))
    .bind(limit)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut results: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "kind": r.try_get::<String, _>("kind").unwrap_or_default(),
                "id": r.try_get::<String, _>("ref_id").unwrap_or_default(),
                "title": r.try_get::<String, _>("title").unwrap_or_default(),
                "subtitle": r.try_get::<String, _>("subtitle").unwrap_or_default(),
                "href": r.try_get::<String, _>("href").unwrap_or_default(),
            })
        })
        .collect();
    // Actions this person may run, matched by name or description: what a role binding grants
    // somewhere counts too (spec 044 / H23), as in `/v1/actions` and MCP; each call is checked on
    // its object. Documents stay with the role.
    let offered = deps
        .tenancy
        .permitted_anywhere(&signed_in.principal, workspace)
        .await?
        .unwrap_or_default();
    let needle = q.to_lowercase();
    for action in deps
        .actions
        .permitted(&|p| offered.contains(p))
        .iter()
        .filter(|a| {
            a.name().to_lowercase().contains(&needle)
                || a.description().to_lowercase().contains(&needle)
        })
        .take(5)
    {
        results.push(json!({
            "kind": "action",
            "id": action.name(),
            "title": action.name(),
            "subtitle": action.description(),
            "href": null,
        }));
    }
    Ok(Json(json!({ "q": q, "results": results })))
}

/// The plugin.
#[derive(Default)]
pub struct SearchPlugin {
    deps: OnceLock<Deps>,
}

impl SearchPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for SearchPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// People in the searcher's teams (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Directory]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_search",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            actions: r.require::<ActionRegistry>(MANIFEST.id)?,
            syncs: Arc::new(tokio::sync::Semaphore::new(2)),
        });
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/search")?])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Indexer(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Reindex(d.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: REINDEX_JOB,
            every: Duration::from_hours(6),
            payload: json!({}),
        }]
    }
}

impl HttpSurface for SearchPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new().route("/", get(search)).with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn queries_are_trimmed_capped_and_prefixed() {
        assert_eq!(super::normalize("   "), None);
        assert_eq!(super::normalize(" acme ").as_deref(), Some("acme"));
        assert_eq!(super::normalize(&"x".repeat(300)).unwrap().len(), 256);
        assert_eq!(
            super::prefix_query("Acme web-site").as_deref(),
            Some("acme:* & web:* & site:*")
        );
        assert_eq!(super::prefix_query("--- !!").as_deref(), None);
        assert_eq!(
            super::prefix_query("a'b:*|c"),
            Some("a:* & b:* & c:*".into())
        );
        assert_eq!(super::like("50%_off"), "%50\\%\\_off%");
    }
}
