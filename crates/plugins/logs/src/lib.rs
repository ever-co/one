//! `logs` — stored, queryable, live logs for every project (rules R78, R79, R106).
//!
//! - **One shape**: the framework's `LogEntry` for the page, the live tail and `0 logs --json`.
//! - **Ingest**: in-process through the `LogSinks` slot (builds, the platform), or
//!   `POST /v1/logs/ingest` from a runtime with its per-environment ingest token (stored hashed).
//! - **Residency (R79)**: a message body is stored only when `retain_bodies` is on (or
//!   `ONE_LOGS_RETAIN_BODIES=1`), **and** the source is request, build, runtime or system, **and**
//!   the body does not look like content (HTML, front-matter, a `ever.yml`). Console bytes are
//!   never stored. Records older than `retention_days` (14) are deleted hourly.
//! - **Hosting lines** (spec 037 / H16, [`hosting`]): records that carry a `resourceId` go to
//!   `p_logs.lines` (partitioned by retention class), under their own body mode
//!   (`ONE_LOGS_RETAIN_BODIES=hosting`), a workspace's narrowing, and a per-workspace rate.
//! - **Degradation (R78)**: the framework's `degradation` kinds are always stored; a `detail` is
//!   free text, so it is kept only where a message body would be.
//! - **Query**: level (a minimum), source, deployment, since/until, degraded or clean, a clamped
//!   limit and a keyset cursor; team-wide is one workspace-scoped query (R74).
//! - **Live tail**: SSE topic `logs:<workspace>:<project>`, authorized like every topic.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod count;
mod drains;
mod hosting;
mod search;
mod source;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_core::{OneError, PendingEvent, WorkspaceId, ordered_ulid};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_logs_api::{
    Degradation, Level, LogEntry, LogSink, LogSinks, MAX_DEGRADATION_DETAIL, Provenance, Source,
    normalize_degradation, normalize_degradation_value,
};
use ever_one_plugin_api::{
    Capability, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration,
    Schedule,
};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use ever_one_tenancy::{Access, ScopeFilter, TenancyAuthorizer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("logs"),
    name: "Logs",
    version: "0.1.0",
    description: "Stored, queryable, live logs for every project (Zero 050 LogEntry).",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::ProgramsRun,
        Capability::SecretsRead,
    ],
    permissions: &["logs:read", "logs:manage"],
    outbound_hosts: &[],
    env: &["ONE_LOGS_RETAIN_BODIES"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_130_000,
        name: "records",
        sql: include_str!("../migrations/20261021130000_records.sql"),
    },
    Migration {
        version: 20_261_031_100_000,
        name: "degradation",
        sql: include_str!("../migrations/20261031100000_degradation.sql"),
    },
    Migration {
        version: 20_261_123_130_000,
        name: "lines",
        sql: include_str!("../migrations/20261123130000_lines.sql"),
    },
    Migration {
        version: 20_261_123_220_000,
        name: "drains",
        sql: include_str!("../migrations/20261123220000_drains.sql"),
    },
    Migration {
        version: 20_261_124_070_000,
        name: "drain_secrets",
        sql: include_str!("../migrations/20261124070000_drain_secrets.sql"),
    },
    Migration {
        version: 20_261_201_090_000,
        name: "lines_workspace_ts",
        sql: include_str!("../migrations/20261201090000_lines_workspace_ts.sql"),
    },
    Migration {
        version: 20_261_214_190_000,
        name: "lines_xid",
        sql: include_str!("../migrations/20261214190000_lines_xid.sql"),
    },
    Migration {
        version: 20_261_214_190_100,
        name: "lines_stored",
        sql: include_str!("../migrations/20261214190100_lines_stored.sql"),
    },
    Migration {
        version: 20_261_214_190_200,
        name: "drains_last",
        sql: include_str!("../migrations/20261214190200_drains_last.sql"),
    },
];

const PRUNE_JOB: &str = "logs.prune";
/// The most records one query returns.
const MAX_LIMIT: i64 = 200;
/// The most records one ingest call accepts.
const MAX_BATCH: usize = 500;
/// The longest message kept.
const MAX_MESSAGE: usize = 8 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Zero records' bodies (and hosting records' unless `retain_hosting_bodies` says).
    retain_bodies: bool,
    /// Hosting records' bodies (spec 037 / H16 decision 5); `None`: as `retain_bodies`.
    retain_hosting_bodies: Option<bool>,
    retention_days: i64,
    /// The days hosting lines are kept (their class); `None`: `retention_days`.
    hosting_retention_days: Option<i64>,
    /// Hosting lines a workspace may send a minute (decision 9); `None`: no limit.
    lines_per_minute: Option<u64>,
}

impl Default for Settings {
    fn default() -> Self {
        let mode = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_LOGS_RETAIN_BODIES")
            .ok()
            .and_then(|v| hosting::Bodies::parse(&v))
            .unwrap_or_default();
        Self {
            retain_bodies: mode == hosting::Bodies::On,
            retain_hosting_bodies: (mode == hosting::Bodies::Hosting).then_some(true),
            retention_days: 14,
            hosting_retention_days: None,
            lines_per_minute: None,
        }
    }
}

impl Settings {
    /// Whether a record's body may be kept by the installation's mode: a hosting record's or a
    /// Zero record's.
    fn keeps_bodies(&self, hosted: bool) -> bool {
        if hosted {
            self.retain_hosting_bodies.unwrap_or(self.retain_bodies)
        } else {
            self.retain_bodies
        }
    }
}

#[derive(Clone)]
struct Deps {
    /// Hosting lines' rate per workspace (decision 9).
    rate: Arc<hosting::RateLimiter>,
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    /// The access scope of a record's environment (spec 044 / H23).
    catalog: ever_one_resources_api::slots::ResourceCatalog,
    settings: Arc<Settings>,
    /// Where a hosted resource's lines are read from.
    sources: source::Sources,
    /// Log drains.
    drains: drains::Drains,
}

/// The plugin.
#[derive(Default)]
pub struct LogsPlugin {
    deps: OnceLock<Deps>,
}

impl LogsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn api(e: sqlx::Error) -> ApiError {
    ApiError::from(pg(e))
}

/// R79: bodies that look like a project's content are never stored, whatever the settings.
fn looks_like_content(message: &str) -> bool {
    let head = message.trim_start();
    let lower = head
        .get(..head.len().min(512))
        .unwrap_or(head)
        .to_ascii_lowercase();
    lower.starts_with("<!doctype")
        || lower.starts_with("<html")
        || lower.contains("<body")
        || head.starts_with("---\n")
        || head.starts_with("---\r\n")
        || (lower.contains("\nteam:") && lower.contains("\ndefaults:"))
        || lower.contains("datarepo:")
}

/// R79: whether free text from a record of `source` may be stored (`hosted`: a hosting record's).
fn may_keep_text(settings: &Settings, source: Source, text: &str, hosted: bool) -> bool {
    settings.keeps_bodies(hosted) && source.may_keep_body() && !looks_like_content(text)
}

fn strip_nul(text: &mut String) {
    if text.contains('\0') {
        text.retain(|c| c != '\0');
    }
}

/// [`strip_nul`] over every string and every key in a JSON value.
fn scrub_json(value: &mut Value) {
    match value {
        Value::String(s) => strip_nul(s),
        Value::Array(items) => items.iter_mut().for_each(scrub_json),
        Value::Object(map) if map.keys().any(|k| k.contains('\0')) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(mut k, mut v)| {
                    strip_nul(&mut k);
                    scrub_json(&mut v);
                    (k, v)
                })
                .collect();
        }
        Value::Object(map) => map.values_mut().for_each(scrub_json),
        _ => {}
    }
}

/// Postgres stores no NUL, in `text` or in `jsonb` (strings and keys alike): one would fail the
/// insert, and with it the whole batch. So every text a record carries, and every string and key
/// in its JSON, loses its NULs here, before the record is judged, stored and sent to the tail.
fn scrub_nuls(e: &mut LogEntry) {
    for text in [&mut e.request_id, &mut e.route, &mut e.tier] {
        strip_nul(text);
    }
    let p = &mut e.provenance;
    for text in [
        &mut e.deployment_id,
        &mut e.env,
        &mut e.message,
        &mut p.model,
        &mut p.version,
        &mut p.data_version,
    ]
    .into_iter()
    .flatten()
    {
        strip_nul(text);
    }
    for value in [&mut p.seed, &mut e.replay].into_iter().flatten() {
        scrub_json(value);
    }
    if let Some(attributes) = e.attributes.take() {
        e.attributes = Some(
            attributes
                .into_iter()
                .map(|(mut k, mut v)| {
                    strip_nul(&mut k);
                    scrub_json(&mut v);
                    (k, v)
                })
                .collect(),
        );
    }
    // A kind is a checked token (a NUL fails it); a detail is free text.
    for detail in e
        .degradation
        .iter_mut()
        .flatten()
        .filter_map(|d| d.detail.as_mut())
    {
        strip_nul(detail);
    }
}

/// The first `n` characters of `text`.
fn first_chars(text: &str, n: usize) -> &str {
    text.char_indices()
        .nth(n)
        .map_or(text, |(end, _)| &text[..end])
}

fn kept_message(settings: &Settings, entry: &LogEntry) -> Option<String> {
    let message = entry.message.as_deref()?;
    if !may_keep_text(
        settings,
        entry.source,
        message,
        entry.hosting.resource_id.is_some(),
    ) {
        return None;
    }
    let mut end = message.len().min(MAX_MESSAGE);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    Some(message[..end].to_owned())
}

/// R78: the record's degradation, normalised (an in-process writer skips the contract's read),
/// with each `detail` kept only where a message body would be (R79); the kinds always are. A
/// detail is judged whole and cut after, as `message` is (and as Zero masks before it cuts), so
/// content past the cut still keeps it out.
fn kept_degradation(settings: &Settings, entry: &LogEntry) -> Option<Vec<Degradation>> {
    let mut kept = normalize_degradation(entry.degradation.iter().flatten().cloned())?;
    for d in &mut kept {
        d.detail = d.detail.take().and_then(|detail| {
            may_keep_text(
                settings,
                entry.source,
                &detail,
                entry.hosting.resource_id.is_some(),
            )
            .then(|| first_chars(&detail, MAX_DEGRADATION_DETAIL).to_owned())
        });
    }
    Some(kept)
}

/// The sink: stores what may be stored, then publishes the batch to the live tail.
struct Sink(Deps);

#[async_trait]
impl LogSink for Sink {
    async fn write(
        &self,
        workspace: WorkspaceId,
        project: &ProjectRef,
        entries: Vec<LogEntry>,
    ) -> Result<(), OneError> {
        store(&self.0, workspace, project, entries).await
    }

    async fn ingest_token(
        &self,
        project: &ProjectRef,
        environment: &str,
    ) -> Result<String, OneError> {
        mint_ingest_token(&self.0.pool, project, environment).await
    }

    async fn revoke_ingest_token(&self, token: &str) -> Result<(), OneError> {
        sqlx::query(
            "UPDATE p_logs.ingest_tokens SET revoked_at = now()
              WHERE token_hash = $1 AND revoked_at IS NULL",
        )
        .bind(ever_one_auth::tokens::hash(token))
        .execute(&self.0.pool)
        .await
        .map_err(pg)?;
        Ok(())
    }
}

/// A deleted project's or team's ingest tokens are revoked, so its runtimes get 401 and stop
/// shipping. (Deleting a team only marks it: its projects stay in the registry, so a token is
/// refused at ingest by its team too, before this has run.)
struct Projects(Deps);

#[async_trait]
impl EventConsumer for Projects {
    fn name(&self) -> &'static str {
        "logs.projects"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(event_type, "project.deleted" | "team.deleted")
    }

    async fn handle(&self, event: &ever_one_core::Event) -> Result<(), OneError> {
        let (sql, key) = if event.event_type == "project.deleted" {
            let Some(project) = event.data.get("id").and_then(Value::as_str) else {
                return Ok(());
            };
            (
                "UPDATE p_logs.ingest_tokens SET revoked_at = now()
                  WHERE project_id = $1 AND revoked_at IS NULL",
                project,
            )
        } else {
            let Some(workspace) = event.topic.strip_prefix("team:") else {
                return Ok(());
            };
            (
                "UPDATE p_logs.ingest_tokens SET revoked_at = now()
                  WHERE workspace_id = $1 AND revoked_at IS NULL",
                workspace,
            )
        };
        sqlx::query(sql)
            .bind(key)
            .execute(&self.0.pool)
            .await
            .map_err(pg)?;
        Ok(())
    }
}

/// A batch's records as columns: one `INSERT … SELECT FROM UNNEST` stores the whole batch, so a
/// batch of 500 is one statement, not 500 round trips.
#[derive(Default)]
struct Rows {
    id: Vec<String>,
    deployment_id: Vec<Option<String>>,
    env: Vec<Option<String>>,
    level: Vec<&'static str>,
    level_rank: Vec<i16>,
    source: Vec<&'static str>,
    route: Vec<String>,
    request_id: Vec<String>,
    tier: Vec<String>,
    cache_hit: Vec<bool>,
    provenance: Vec<Value>,
    attributes: Vec<Option<Value>>,
    replay: Vec<Option<Value>>,
    message: Vec<Option<String>>,
    ts: Vec<OffsetDateTime>,
    degradation: Vec<Option<Value>>,
}

impl Rows {
    fn push(&mut self, id: &str, e: &LogEntry) {
        self.id.push(id.to_owned());
        self.deployment_id.push(e.deployment_id.clone());
        self.env.push(e.env.clone());
        self.level.push(e.level.as_str());
        self.level_rank.push(e.level.rank());
        self.source.push(e.source.as_str());
        self.route.push(e.route.clone());
        self.request_id.push(e.request_id.clone());
        self.tier.push(e.tier.clone());
        self.cache_hit.push(e.cache_hit);
        self.provenance
            .push(serde_json::to_value(&e.provenance).unwrap_or(Value::Null));
        self.attributes.push(
            e.attributes
                .as_ref()
                .map(|a| serde_json::to_value(a).unwrap_or(Value::Null)),
        );
        self.replay.push(e.replay.clone());
        self.message.push(e.message.clone());
        self.ts.push(e.timestamp);
        self.degradation.push(
            e.degradation
                .as_ref()
                .and_then(|d| serde_json::to_value(d).ok()),
        );
    }

    async fn insert(
        self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        workspace: WorkspaceId,
        project: &ProjectRef,
    ) -> Result<(), OneError> {
        sqlx::query(
            "INSERT INTO p_logs.records
                (id, workspace_id, project_id, deployment_id, env, level, level_rank, source,
                 route, request_id, tier, cache_hit, provenance, attributes, replay, message, ts,
                 degradation)
             SELECT r.id, $1, $2, r.deployment_id, r.env, r.level, r.level_rank, r.source,
                    r.route, r.request_id, r.tier, r.cache_hit, r.provenance, r.attributes,
                    r.replay, r.message, r.ts, r.degradation
               FROM UNNEST($3::text[], $4::text[], $5::text[], $6::text[], $7::smallint[],
                           $8::text[], $9::text[], $10::text[], $11::text[], $12::boolean[],
                           $13::jsonb[], $14::jsonb[], $15::jsonb[], $16::text[],
                           $17::timestamptz[], $18::jsonb[])
                 AS r(id, deployment_id, env, level, level_rank, source, route, request_id,
                      tier, cache_hit, provenance, attributes, replay, message, ts,
                      degradation)",
        )
        .bind(workspace.to_string())
        .bind(&project.id)
        .bind(self.id)
        .bind(self.deployment_id)
        .bind(self.env)
        .bind(self.level)
        .bind(self.level_rank)
        .bind(self.source)
        .bind(self.route)
        .bind(self.request_id)
        .bind(self.tier)
        .bind(self.cache_hit)
        .bind(self.provenance)
        .bind(self.attributes)
        .bind(self.replay)
        .bind(self.message)
        .bind(self.ts)
        .bind(self.degradation)
        .execute(&mut **tx)
        .await
        .map_err(pg)?;
        Ok(())
    }
}

/// The id of a line about to be stored. Pages and drains read lines by `(ts, id)`, so the lines of
/// one moment keep the order they were written in.
fn line_id() -> String {
    ordered_ulid().to_string().to_lowercase()
}

async fn store(
    deps: &Deps,
    workspace: WorkspaceId,
    project: &ProjectRef,
    entries: Vec<LogEntry>,
) -> Result<(), OneError> {
    // Console output is a terminal stream, not a log: never stored, never re-broadcast here.
    let (hosted, entries): (Vec<LogEntry>, Vec<LogEntry>) = entries
        .into_iter()
        .filter(|e| e.source != Source::Console)
        .take(MAX_BATCH)
        .partition(|e| e.hosting.resource_id.is_some());
    // Spec 037 / H16 decision 7: a hosted workload's lines have their own table.
    if !hosted.is_empty() {
        hosting::store(deps, workspace, project, hosted).await?;
    }
    if entries.is_empty() {
        return Ok(());
    }
    let mut rows = Rows::default();
    let mut live = Vec::with_capacity(entries.len());
    for mut e in entries {
        scrub_nuls(&mut e);
        let id = line_id();
        let message = kept_message(&deps.settings, &e);
        let degradation = kept_degradation(&deps.settings, &e);
        e.message = message;
        e.degradation = degradation;
        rows.push(&id, &e);
        e.id = Some(id);
        live.push(e);
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    rows.insert(&mut tx, workspace, project).await?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("logs:{workspace}:{}", project.id),
            "logs.appended",
            json!({ "project": project.slug, "entries": live }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

// ── query ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct LogQuery {
    project: Option<String>,
    deployment: Option<String>,
    level: Option<String>,
    source: Option<String>,
    since: Option<String>,
    until: Option<String>,
    /// `true` keeps degraded records only, `false` clean ones only (Zero `LogQuery.degraded`).
    degraded: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    items: Vec<Value>,
    next_cursor: Option<String>,
}

fn parse_time(s: Option<&str>) -> Option<OffsetDateTime> {
    s.and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
}

fn encode_cursor(ts: OffsetDateTime, id: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}|{id}", ts.format(&Rfc3339).unwrap_or_default()))
}

fn decode_cursor(c: &str) -> Option<(OffsetDateTime, String)> {
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(c).ok()?).ok()?;
    let (ts, id) = raw.split_once('|')?;
    Some((OffsetDateTime::parse(ts, &Rfc3339).ok()?, id.to_owned()))
}

fn entry_json(r: &sqlx::postgres::PgRow, slug: Option<&str>) -> Result<Value, sqlx::Error> {
    let level: String = r.try_get("level")?;
    let source: String = r.try_get("source")?;
    let e = LogEntry {
        hosting: ever_one_logs_api::Hosting::default(),
        id: Some(r.try_get("id")?),
        request_id: r.try_get("request_id")?,
        route: r.try_get("route")?,
        tier: r.try_get("tier")?,
        cache_hit: r.try_get("cache_hit")?,
        provenance: serde_json::from_value::<Provenance>(r.try_get::<Value, _>("provenance")?)
            .unwrap_or_default(),
        timestamp: r.try_get("ts")?,
        level: Level::parse(&level).unwrap_or(Level::Info),
        source: Source::parse(&source).unwrap_or(Source::System),
        deployment_id: r.try_get("deployment_id")?,
        env: r.try_get("env")?,
        message: r.try_get("message")?,
        attributes: r
            .try_get::<Option<Value>, _>("attributes")?
            .and_then(|v| serde_json::from_value(v).ok()),
        replay: r.try_get("replay")?,
        degradation: r
            .try_get::<Option<Value>, _>("degradation")?
            .as_ref()
            .and_then(normalize_degradation_value),
    };
    let mut v = serde_json::to_value(e).unwrap_or(Value::Null);
    if let (Some(slug), Some(obj)) = (slug, v.as_object_mut()) {
        obj.insert("project".into(), Value::String(slug.to_owned()));
    }
    Ok(v)
}

/// Spec 044 / H23: `logs:read` (a sensitive read) held somewhere, what the page then keeps (the
/// records of the environments the principal reaches), and the project `slug` names, which is
/// not found when nothing of it is reachable (decision 10).
async fn reader(
    deps: &Deps,
    p: &ever_one_core::Principal,
    slug: Option<&str>,
) -> ApiResult<(Access, Kept, Option<ProjectRef>)> {
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, p, "logs:read").await?;
    let keep = Kept::new(
        deps.tenancy
            .visible(p, access.workspace, "logs:read")
            .await?,
    );
    let project = match slug.filter(|s| !s.is_empty()) {
        Some(slug) => Some(deps.projects.resolve(access.workspace, slug).await?),
        None => None,
    };
    if project.as_ref().is_some_and(|p| !keep.touches(&p.id)) {
        return Err(OneError::not_found("project").into());
    }
    Ok((access, keep, project))
}

async fn query(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<LogQuery>,
) -> ApiResult<Json<Page>> {
    let (access, mut keep, project) = reader(&deps, &p, q.project.as_deref()).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, MAX_LIMIT);
    let level = match q.level.as_deref() {
        Some(l) => Some(Level::parse(l).ok_or_else(|| ApiError::invalid("unknown level"))?),
        None => None,
    };
    let source = match q.source.as_deref() {
        Some(s) => Some(Source::parse(s).ok_or_else(|| ApiError::invalid("unknown source"))?),
        None => None,
    };
    let degraded = match q.degraded.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        Some(_) => return Err(ApiError::invalid("degraded is true or false")),
        None => None,
    };
    // An invalid or inverted bound is dropped, not rejected.
    let (mut since, mut until) = (
        parse_time(q.since.as_deref()),
        parse_time(q.until.as_deref()),
    );
    if let (Some(s), Some(u)) = (since, until)
        && s > u
    {
        since = None;
        until = None;
    }
    let cursor = q.cursor.as_deref().and_then(decode_cursor);
    let rows = sqlx::query(
        "SELECT * FROM p_logs.records
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR project_id = $2)
            AND ($3::text IS NULL OR deployment_id = $3)
            AND ($4::smallint IS NULL OR level_rank >= $4)
            AND ($5::text IS NULL OR source = $5)
            AND ($6::timestamptz IS NULL OR ts >= $6)
            AND ($7::timestamptz IS NULL OR ts <= $7)
            AND ($8::timestamptz IS NULL OR (ts, id) < ($8, $9::text))
            AND ($10::boolean IS NULL OR (degradation IS NOT NULL) = $10)
          ORDER BY ts DESC, id DESC
          LIMIT $11",
    )
    .bind(access.workspace.to_string())
    .bind(project.as_ref().map(|p| p.id.as_str()))
    .bind(q.deployment.as_deref())
    .bind(level.map(Level::rank))
    .bind(source.map(Source::as_str))
    .bind(since)
    .bind(until)
    .bind(cursor.as_ref().map(|c| c.0))
    .bind(cursor.as_ref().map(|c| c.1.as_str()))
    .bind(degraded)
    .bind(limit + 1)
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    let more = i64::try_from(rows.len()).unwrap_or(0) > limit;
    let rows = &rows[..rows.len().min(usize::try_from(limit).unwrap_or(0))];
    let slugs = if project.is_none() {
        deps.projects
            .list(access.workspace)
            .await?
            .into_iter()
            .map(|p| (p.id, p.slug))
            .collect::<std::collections::HashMap<_, _>>()
    } else {
        std::collections::HashMap::new()
    };
    let mut items = Vec::with_capacity(rows.len());
    // A filtered page can be shorter: the cursor follows the rows read.
    for r in rows {
        let pid: String = r.try_get("project_id").map_err(api)?;
        let env: Option<String> = r.try_get("env").map_err(api)?;
        if !keep.passes(&deps, access.workspace, &pid, env).await? {
            continue;
        }
        let slug = project
            .as_ref()
            .map(|p| p.slug.as_str())
            .or_else(|| slugs.get(&pid).map(String::as_str));
        items.push(entry_json(r, slug).map_err(api)?);
    }
    let next_cursor = if more {
        rows.last().and_then(|r| {
            Some(encode_cursor(
                r.try_get("ts").ok()?,
                &r.try_get::<String, _>("id").ok()?,
            ))
        })
    } else {
        None
    };
    Ok(Json(Page { items, next_cursor }))
}

/// What a query keeps of the records it read (spec 044 / H23 decision 9): those of the
/// environments a role binding reaches, one catalog read per environment the page names.
struct Kept {
    filter: ScopeFilter,
    seen: std::collections::HashMap<(String, Option<String>), bool>,
}

impl Kept {
    fn new(filter: ScopeFilter) -> Self {
        Self {
            filter,
            seen: std::collections::HashMap::new(),
        }
    }

    /// Whether anything of the project `project_id` can pass (decision 10: not found otherwise).
    fn touches(&self, project_id: &str) -> bool {
        match &self.filter {
            ScopeFilter::All => true,
            ScopeFilter::Only(reaches) => reaches.iter().any(|r| r.touches(project_id)),
        }
    }

    /// Whether a record of the project `project_id`, in its environment `env` when it names one,
    /// passes.
    async fn passes(
        &mut self,
        deps: &Deps,
        workspace: WorkspaceId,
        project_id: &str,
        env: Option<String>,
    ) -> Result<bool, OneError> {
        if matches!(self.filter, ScopeFilter::All) {
            return Ok(true);
        }
        let key = (project_id.to_owned(), env);
        if let Some(passes) = self.seen.get(&key) {
            return Ok(*passes);
        }
        let object = match key.1.as_deref() {
            Some(name) => {
                ever_one_resources_api::slots::ScopeOf::EnvironmentNamed { project_id, name }
            }
            None => ever_one_resources_api::slots::ScopeOf::Project(project_id),
        };
        let passes = deps
            .catalog
            .access_scope(workspace, object)
            .await?
            .is_some_and(|scope| self.filter.matches(&scope));
        self.seen.insert(key, passes);
        Ok(passes)
    }
}

// ── ingest from runtimes ────────────────────────────────────────────────────

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

#[derive(Debug, Deserialize)]
struct Ingest {
    entries: Vec<LogEntry>,
}

async fn ingest(
    State(deps): State<Deps>,
    headers: HeaderMap,
    Json(body): Json<Ingest>,
) -> ApiResult<StatusCode> {
    let token = bearer(&headers).ok_or_else(ApiError::unauthenticated)?;
    let row = sqlx::query(
        "SELECT workspace_id, project_id, env FROM p_logs.ingest_tokens
          WHERE token_hash = $1 AND revoked_at IS NULL",
    )
    .bind(ever_one_auth::tokens::hash(token))
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(ApiError::unauthenticated)?;
    let project_id: String = row.try_get("project_id").map_err(api)?;
    let env: String = row.try_get("env").map_err(api)?;
    // A token whose project is gone, or whose team is deleted, is as good as revoked.
    let project = match deps.projects.by_id(&project_id).await {
        Ok(project) => project,
        Err(OneError::NotFound(_)) => return Err(ApiError::unauthenticated()),
        Err(e) => return Err(e.into()),
    };
    let team_deleted: Option<bool> =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM one_workspaces WHERE id = $1")
            .bind(project.workspace.to_string())
            .fetch_optional(&deps.pool)
            .await
            .map_err(api)?;
    if team_deleted != Some(false) {
        return Err(ApiError::unauthenticated());
    }
    if body.entries.len() > MAX_BATCH {
        return Err(ApiError::invalid(format!(
            "at most {MAX_BATCH} records per call"
        )));
    }
    let entries = body
        .entries
        .into_iter()
        .map(|mut e| {
            e.env = Some(env.clone());
            // A runtime's token speaks for its environment, not for a hosted resource: what it
            // sends is a Zero record, never a hosting line (spec 037 / H16 decision 4).
            e.hosting = ever_one_logs_api::Hosting::default();
            e
        })
        .collect();
    store(&deps, project.workspace, &project, entries).await?;
    Ok(StatusCode::ACCEPTED)
}

/// What a log ingest token starts with (spec 081): the assistant's scrubbing hides it by its
/// whole shape (`ever_one_secrets_api::redact`). Tokens issued before have no prefix and keep
/// working: a token is found by the hash of the whole token.
const INGEST_PREFIX: &str = "olog_";

/// A new ingest token: [`INGEST_PREFIX`] and 32 random bytes.
fn new_ingest_token() -> String {
    format!("{INGEST_PREFIX}{}", ever_one_auth::tokens::generate())
}

/// Mints an ingest token for a runtime (`hosting` reaches this through the `LogSinks` slot).
async fn mint_ingest_token(
    pool: &PgPool,
    project: &ProjectRef,
    environment: &str,
) -> Result<String, OneError> {
    let token = new_ingest_token();
    sqlx::query(
        "INSERT INTO p_logs.ingest_tokens (token_hash, workspace_id, project_id, env)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(ever_one_auth::tokens::hash(&token))
    .bind(project.workspace.to_string())
    .bind(&project.id)
    .bind(environment)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(token)
}

struct Prune(Deps);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        // Hosting lines: each class's expired lines (spec 037 / H16 decision 7).
        if let Err(e) = hosting::prune(&self.0, OffsetDateTime::now_utc()).await {
            return JobOutcome::Retry(e.to_string());
        }
        let days = i32::try_from(self.0.settings.retention_days.clamp(1, 365)).unwrap_or(14);
        // In slices, so a large backlog never holds one long transaction.
        for _ in 0..50 {
            match sqlx::query(
                "DELETE FROM p_logs.records WHERE id IN (
                    SELECT id FROM p_logs.records WHERE ts < now() - make_interval(days => $1)
                    LIMIT 5000)",
            )
            .bind(days)
            .execute(&self.0.pool)
            .await
            {
                Ok(r) if r.rows_affected() == 0 => break,
                Ok(_) => {}
                Err(e) => return JobOutcome::Retry(e.to_string()),
            }
        }
        // A workspace deleted with no event heard (an account's personal workspace goes with the
        // account, without `team.deleted`): ingest refuses its tokens already; revoked here, they
        // also age out below.
        if let Err(e) = sqlx::query(
            "UPDATE p_logs.ingest_tokens t SET revoked_at = now()
               FROM one_workspaces w
              WHERE w.id = t.workspace_id AND w.deleted_at IS NOT NULL AND t.revoked_at IS NULL",
        )
        .execute(&self.0.pool)
        .await
        {
            tracing::warn!(error = %e, "logs: a deleted workspace's ingest tokens were not revoked");
        }
        if let Err(e) = sqlx::query(
            "DELETE FROM p_logs.ingest_tokens WHERE revoked_at < now() - interval '30 days'",
        )
        .execute(&self.0.pool)
        .await
        {
            tracing::warn!(error = %e, "logs: old revoked ingest tokens were not removed");
        }
        JobOutcome::Done
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for LogsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Spec 044 / H23: role bindings grant `logs:read` (a sensitive read) inside their scope;
    /// the query keeps the records of the environments the principal reaches.
    fn hosting_verbs(&self) -> bool {
        true
    }

    /// A drain's secret fields (spec 037 / H16).
    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[ever_one_plugin_api::SealedColumn {
            table: "p_logs.drains",
            column: "secrets_sealed",
            key: &["id"],
            aad: "logs-drains:{id}",
            seals_plain: false,
        }]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_logs",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            catalog: r
                .get::<ever_one_resources_api::slots::ResourceCatalog>()
                .unwrap_or_default(),
            settings: Arc::new(settings(cx.config())?),
            rate: Arc::new(hosting::RateLimiter::default()),
            sources: source::Sources {
                specs: r
                    .get::<ever_one_resources_api::slots::ResourceSpecs>()
                    .unwrap_or_default(),
                directory: r
                    .get::<ever_one_deploy_api::workload_target::TargetDirectory>()
                    .unwrap_or_default(),
                targets: r
                    .get::<ever_one_deploy_api::workload_target::WorkloadTargets>()
                    .unwrap_or_default(),
            },
            drains: drains::Drains::new(
                r.get::<ever_one_logs_api::drain::LogDrains>()
                    .unwrap_or_default(),
                r.get::<ever_one_programs::Starter>(),
                r.get::<Arc<ever_one_crypto::Sealer>>(),
            ),
        };
        r.require::<LogSinks>(MANIFEST.id)?
            .install(Arc::new(Sink(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        // Counting for an alert's `log` rule (spec 037 / H16).
        if let Some(counts) = r.get::<ever_one_logs_api::count::LogCounts>() {
            counts
                .install(Arc::new(count::Counter(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/logs")?,
            registrar.page("/projects/:project/logs")?,
        ])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Projects(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }

    /// Drains deliver through a program (spec 037 / H16).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| vec![ever_one_programs::contribute(drains::Deliver(d.clone()))])
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(Prune(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(drains::Tick(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![
            Schedule {
                kind: PRUNE_JOB,
                every: Duration::from_hours(1),
                payload: json!({}),
            },
            Schedule {
                kind: drains::TICK_JOB,
                every: Duration::from_mins(1),
                payload: json!({}),
            },
        ]
    }
}

impl HttpSurface for LogsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(query))
            .route("/ingest", post(ingest))
            .merge(source::routes())
            .merge(drains::routes())
            .merge(search::routes())
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "logs:",
            access: TopicAccess::Workspace {
                permission: "logs:read",
            },
        }]
    }
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("logs.appended", &["project", "entries", "count"]),
            ("logs.drain_paused", &["drain", "name", "error"]),
        ]
    }
}

#[cfg(test)]
mod tests {
    use ever_one_logs_api::{Degradation, Level, LogEntry, Provenance, Source};
    use time::OffsetDateTime;

    use super::{
        MAX_DEGRADATION_DETAIL, Settings, decode_cursor, encode_cursor, kept_degradation,
        kept_message, looks_like_content, scrub_nuls,
    };

    /// Spec 081: a new ingest token carries its prefix, and the assistant's scrubbing hides it
    /// by its whole shape.
    #[test]
    fn a_new_ingest_token_is_scrubbed_by_its_shape() {
        use ever_one_secrets_api::redact::{KEY_LABEL, scrub_key_shapes};

        let token = super::new_ingest_token();
        assert!(token.starts_with("olog_"), "{token}");
        assert_eq!(
            scrub_key_shapes(&format!("Authorization: Bearer {token}")),
            format!("Authorization: Bearer {KEY_LABEL}")
        );
    }

    fn entry(source: Source, message: &str) -> LogEntry {
        LogEntry {
            hosting: ever_one_logs_api::Hosting::default(),
            id: None,
            request_id: String::new(),
            route: "/".into(),
            tier: String::new(),
            cache_hit: false,
            provenance: Provenance::default(),
            timestamp: OffsetDateTime::UNIX_EPOCH,
            level: Level::Info,
            source,
            deployment_id: None,
            env: None,
            message: Some(message.into()),
            attributes: None,
            replay: None,
            degradation: None,
        }
    }

    fn degraded(source: Source, detail: &str) -> LogEntry {
        LogEntry {
            hosting: ever_one_logs_api::Hosting::default(),
            degradation: Some(vec![
                Degradation {
                    kind: "safe-template".into(),
                    detail: Some(detail.into()),
                },
                Degradation {
                    kind: "skeleton".into(),
                    detail: None,
                },
            ]),
            ..entry(source, "GET /jobs 200")
        }
    }

    fn details(kept: Option<Vec<Degradation>>) -> Vec<(String, Option<String>)> {
        kept.unwrap_or_default()
            .into_iter()
            .map(|d| (d.kind, d.detail))
            .collect()
    }

    #[test]
    fn bodies_follow_r79() {
        let off = Settings {
            retain_bodies: false,
            retention_days: 14,
            ..Settings::default()
        };
        let on = Settings {
            retain_bodies: true,
            retention_days: 14,
            ..Settings::default()
        };
        assert_eq!(kept_message(&off, &entry(Source::Build, "compiled")), None);
        assert_eq!(
            kept_message(&on, &entry(Source::Build, "compiled")).as_deref(),
            Some("compiled")
        );
        assert_eq!(kept_message(&on, &entry(Source::Console, "ls")), None);
        assert_eq!(
            kept_message(&on, &entry(Source::Request, "<!DOCTYPE html><html>")),
            None
        );
        assert!(looks_like_content("---\ntitle: x\n---"));
        assert!(!looks_like_content("GET /jobs 200 12ms"));
    }

    #[test]
    fn degradation_details_follow_r79() {
        let off = Settings {
            retain_bodies: false,
            retention_days: 14,
            ..Settings::default()
        };
        let on = Settings {
            retain_bodies: true,
            retention_days: 14,
            ..Settings::default()
        };
        let kinds_only = vec![
            ("safe-template".to_owned(), None),
            ("skeleton".to_owned(), None),
        ];
        // The kinds are always kept; the detail only where a message body would be.
        assert_eq!(
            details(kept_degradation(
                &off,
                &degraded(Source::Request, "plan failed")
            )),
            kinds_only
        );
        assert_eq!(
            details(kept_degradation(
                &on,
                &degraded(Source::Request, "plan failed")
            )),
            vec![
                ("safe-template".to_owned(), Some("plan failed".to_owned())),
                ("skeleton".to_owned(), None),
            ]
        );
        assert_eq!(
            details(kept_degradation(&on, &degraded(Source::Console, "ls"))),
            kinds_only
        );
        assert_eq!(
            details(kept_degradation(
                &on,
                &degraded(Source::Runtime, "<!doctype html><html>")
            )),
            kinds_only
        );
        // An in-process writer's record is normalised too; a clean one stays clean.
        let mut odd = entry(Source::Build, "x");
        odd.degradation = Some(vec![Degradation {
            kind: "Not A Kind".into(),
            detail: None,
        }]);
        assert_eq!(kept_degradation(&on, &odd), None);
        assert_eq!(kept_degradation(&on, &entry(Source::Build, "x")), None);
    }

    #[test]
    fn a_detail_is_judged_whole_then_cut() {
        let on = Settings {
            retain_bodies: true,
            retention_days: 14,
            ..Settings::default()
        };
        // As ingest reads it: the contract keeps the detail whole.
        let read = |detail: &str| -> LogEntry {
            serde_json::from_value(serde_json::json!({
                "timestamp": "2026-10-20T10:00:00Z", "level": "warn", "source": "request",
                "degradation": [{ "kind": "safe-template", "detail": detail }],
            }))
            .unwrap()
        };
        // Page content whose tell sits past the cut is still content.
        let content = format!("{}<body>", "a".repeat(MAX_DEGRADATION_DETAIL + 20));
        assert_eq!(
            details(kept_degradation(&on, &read(&content))),
            vec![("safe-template".to_owned(), None)]
        );
        // A long note is kept, cut to the limit.
        let long = "é".repeat(MAX_DEGRADATION_DETAIL + 50);
        let kept = details(kept_degradation(&on, &read(&long)));
        assert_eq!(
            kept[0].1.as_deref().map(|d| d.chars().count()),
            Some(MAX_DEGRADATION_DETAIL)
        );
    }

    #[test]
    fn nuls_never_reach_postgres() {
        let on = Settings {
            retain_bodies: true,
            retention_days: 14,
            ..Settings::default()
        };
        // As ingest reads it: NULs in every text field, and in JSON strings and keys.
        let mut e: LogEntry = serde_json::from_value(serde_json::json!({
            "requestId": "req\u{0}-1", "route": "/jo\u{0}bs", "tier": "cach\u{0}ed",
            "provenance": { "model": "m\u{0}", "version": "v\u{0}", "seed": "s\u{0}",
                            "dataVersion": "d\u{0}" },
            "timestamp": "2026-10-20T10:00:00Z", "level": "warn", "source": "runtime",
            "deploymentId": "dpl\u{0}_1", "env": "prod\u{0}uction", "message": "GET /\u{0} 200",
            "attributes": { "k\u{0}": "v\u{0}", "deep": { "in\u{0}": ["x\u{0}", 1] } },
            "replay": { "pl\u{0}an": ["st\u{0}ep"] },
            "degradation": [{ "kind": "safe-template", "detail": "plan\u{0} failed" },
                            { "kind": "skeleton", "detail": "\u{0}\u{0}" }],
        }))
        .unwrap();
        assert!(serde_json::to_string(&e).unwrap().contains("\\u0000"));
        scrub_nuls(&mut e);
        assert!(
            !serde_json::to_string(&e).unwrap().contains("\\u0000"),
            "{e:?}"
        );
        assert_eq!(
            (e.request_id.as_str(), e.route.as_str(), e.tier.as_str()),
            ("req-1", "/jobs", "cached")
        );
        assert_eq!(e.deployment_id.as_deref(), Some("dpl_1"));
        assert_eq!(e.env.as_deref(), Some("production"));
        assert_eq!(e.provenance.model.as_deref(), Some("m"));
        assert_eq!(e.provenance.seed, Some(serde_json::json!("s")));
        assert_eq!(
            serde_json::to_value(&e.attributes).unwrap(),
            serde_json::json!({ "k": "v", "deep": { "in": ["x", 1] } })
        );
        assert_eq!(e.replay, Some(serde_json::json!({ "plan": ["step"] })));
        assert_eq!(kept_message(&on, &e).as_deref(), Some("GET / 200"));
        // A detail that was only NULs is no detail.
        assert_eq!(
            details(kept_degradation(&on, &e)),
            vec![
                ("safe-template".to_owned(), Some("plan failed".to_owned())),
                ("skeleton".to_owned(), None),
            ]
        );
    }

    #[test]
    fn cursors_round_trip() {
        let ts = OffsetDateTime::UNIX_EPOCH;
        let c = encode_cursor(ts, "01abc");
        assert_eq!(decode_cursor(&c), Some((ts, "01abc".into())));
        assert_eq!(decode_cursor("garbage!"), None);
    }
}
