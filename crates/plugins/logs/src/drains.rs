//! Log drains (spec 037 / H16 decision 11): a workspace's hosting lines sent to a
//! destination of its own, through a provider of the [`LogDrains`] slot.
//!
//! - A drain (`p_logs.drains`) has a kind and its config, filters (projects, environments,
//!   resources, sources, a minimum level), the labels it wants on each record, and a mode.
//! - **`durable`**: a cursor over stored `lines` (those with a body), at least once, in the order
//!   they were stored ([`Position`]), so a line that comes late or from a clock that is ahead
//!   hides no other. The program `logs.drains.deliver` (one per drain at a time) sends batches of
//!   [`BATCH`] after the cursor and moves it only after the destination took them, so a killed
//!   worker resumes where it was. A failure is retried with back-off; after [`PAUSE_AFTER`] of
//!   failures the drain is paused with a `logs.drain_paused` event. The job `logs.drains` (every
//!   minute) starts the program for every durable drain that is not paused.
//! - **`best-effort`**: fed from the ingest stream before the body rules, through a bounded
//!   queue of [`QUEUE`] records per drain; what does not fit, or what the destination refuses,
//!   is dropped and counted.
//!
//! Managing drains needs `logs:manage` (an admin's verb): a drain sends a workspace's lines
//! away.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get, routing::post};
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_logs_api::drain::{DRAIN_LABELS, DrainError, DrainRecord, LogDrains};
use ever_one_logs_api::{Level, LogEntry, Source};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use ever_one_tenancy::Access;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Deps;

/// Lines a durable delivery sends at a time.
pub(crate) const BATCH: i64 = 500;
/// A destination that has failed this long is paused.
pub(crate) const PAUSE_AFTER: time::Duration = time::Duration::hours(24);
/// Records a best-effort drain holds for its destination.
pub(crate) const QUEUE: usize = 10_000;
/// The job that starts durable deliveries.
pub(crate) const TICK_JOB: &str = "logs.drains";

/// What a drain keeps of the lines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filters {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    projects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    environments: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_level: Option<String>,
}

impl Filters {
    fn check(&self) -> Result<(), String> {
        if let Some(level) = &self.min_level
            && Level::parse(level).is_none()
        {
            return Err(format!("unknown level {level:?}"));
        }
        for source in &self.sources {
            if Source::parse(source).is_none() {
                return Err(format!("unknown source {source:?}"));
            }
        }
        Ok(())
    }

    fn min_rank(&self) -> Option<i16> {
        self.min_level
            .as_deref()
            .and_then(Level::parse)
            .map(Level::rank)
    }

    /// Whether a record of these facts passes.
    fn keeps(
        &self,
        project: &str,
        environment: Option<&str>,
        resource: &str,
        e: &LogEntry,
    ) -> bool {
        let any = |list: &[String], v: Option<&str>| {
            list.is_empty() || v.is_some_and(|v| list.iter().any(|x| x == v))
        };
        any(&self.projects, Some(project))
            && any(&self.environments, environment)
            && any(&self.resources, Some(resource))
            && any(&self.sources, Some(e.source.as_str()))
            && self.min_rank().is_none_or(|r| e.level.rank() >= r)
    }
}

/// A drain as stored.
#[derive(Debug, Clone)]
pub(crate) struct Drain {
    id: String,
    workspace: String,
    name: String,
    kind: String,
    config: Value,
    filters: Filters,
    labels: Vec<String>,
    /// The kind's secret fields, sealed.
    secrets_sealed: Option<String>,
}

/// The associated data a drain's secrets are sealed with.
fn aad(id: &str) -> String {
    format!("logs-drains:{id}")
}

impl Drain {
    /// The config the kind sends with: the stored one and the opened secrets.
    fn config(&self, sealer: Option<&ever_one_crypto::Sealer>) -> Result<Value, String> {
        let Some(ciphertext) = &self.secrets_sealed else {
            return Ok(self.config.clone());
        };
        let sealer = sealer.ok_or("this installation cannot open the drain's secrets")?;
        let opened = sealer
            .open_str(ciphertext, &aad(&self.id))
            .map_err(|e| format!("the drain's secrets do not open: {e}"))?;
        let mut config = self.config.clone();
        if let (Some(into), Ok(Value::Object(secrets))) = (
            config.as_object_mut(),
            serde_json::from_str::<Value>(&opened),
        ) {
            into.extend(secrets);
        }
        Ok(config)
    }

    fn from_row(r: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            workspace: r.try_get("workspace_id")?,
            name: r.try_get("name")?,
            kind: r.try_get("kind")?,
            config: r.try_get("config")?,
            filters: serde_json::from_value(r.try_get("filters")?).unwrap_or_default(),
            labels: r.try_get("labels")?,
            secrets_sealed: r.try_get("secrets_sealed")?,
        })
    }

    /// The labels of a record, as this drain asked for them.
    fn labels(&self, all: [(&str, Option<&str>); 7]) -> BTreeMap<String, String> {
        all.into_iter()
            .filter(|(k, _)| self.labels.iter().any(|l| l == k))
            .filter_map(|(k, v)| v.map(|v| (k.to_owned(), v.to_owned())))
            .collect()
    }
}

/// The process key's process (`web/0` → `web`).
fn process_of(key: Option<&str>) -> Option<&str> {
    key.map(|k| k.split_once('/').map_or(k, |(p, _)| p))
}

// ── the REST surface ────────────────────────────────────────────────────────

/// A drain to create.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDrain {
    name: String,
    kind: String,
    config: Value,
    #[serde(default)]
    filters: Filters,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default = "durable")]
    mode: String,
}

fn durable() -> String {
    "durable".into()
}

/// The routes, under `/v1/logs`.
pub(crate) fn routes() -> Router<Deps> {
    Router::new()
        .route("/drains", get(list).post(create))
        .route("/drains/{id}", axum::routing::delete(remove))
        .route("/drains/{id}/test", post(test))
        .route("/drains/{id}/resume", post(resume))
}

async fn manager(deps: &Deps, p: &ever_one_core::Principal) -> ApiResult<Access> {
    Ok(Access::require_anywhere(&deps.pool, &deps.tenancy, p, "logs:manage").await?)
}

fn view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let at = |c: &str| -> Result<Option<String>, sqlx::Error> {
        Ok(r.try_get::<Option<OffsetDateTime>, _>(c)?
            .and_then(|t| t.format(&Rfc3339).ok()))
    };
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "name": r.try_get::<String, _>("name")?,
        "kind": r.try_get::<String, _>("kind")?,
        "mode": r.try_get::<String, _>("mode")?,
        "filters": r.try_get::<Value, _>("filters")?,
        "labels": r.try_get::<Vec<String>, _>("labels")?,
        "delivered": r.try_get::<i64, _>("delivered")?,
        "dropped": r.try_get::<i64, _>("dropped")?,
        "failing_since": at("failing_since")?,
        "last_error": r.try_get::<Option<String>, _>("last_error")?,
        "paused_at": at("paused_at")?,
    }))
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let access = manager(&deps, &p).await?;
    let rows = sqlx::query("SELECT * FROM p_logs.drains WHERE workspace_id = $1 ORDER BY name")
        .bind(access.workspace.to_string())
        .fetch_all(&deps.pool)
        .await
        .map_err(crate::api)?;
    let items = rows
        .iter()
        .map(view)
        .collect::<Result<Vec<_>, _>>()
        .map_err(crate::api)?;
    Ok(Json(json!({ "items": items })))
}

async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<NewDrain>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let access = manager(&deps, &p).await?;
    let name = body.name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(ApiError::invalid("a drain's name is 1 to 64 characters"));
    }
    let kind = deps
        .drains
        .kinds
        .get(&body.kind)
        .ok_or_else(|| ApiError::invalid(format!("no drain kind {:?}", body.kind)))?;
    kind.validate(&body.config).map_err(ApiError::invalid)?;
    body.filters.check().map_err(ApiError::invalid)?;
    if let Some(label) = body
        .labels
        .iter()
        .find(|l| !DRAIN_LABELS.contains(&l.as_str()))
    {
        return Err(ApiError::invalid(format!("unknown label {label:?}")));
    }
    if body.mode != "durable" && body.mode != "best_effort" {
        return Err(ApiError::invalid("mode is durable or best_effort"));
    }
    let id = format!("drn_{}", ulid::Ulid::new().to_string().to_lowercase());
    // The kind's secret fields are sealed apart and never stored in `config`.
    let mut config = body.config.clone();
    let mut secrets = serde_json::Map::new();
    if let Some(object) = config.as_object_mut() {
        for field in kind.secret_fields() {
            if let Some(value) = object.remove(*field) {
                secrets.insert((*field).to_owned(), value);
            }
        }
    }
    let ciphertext = if secrets.is_empty() {
        None
    } else {
        let sealer =
            deps.drains.sealer.as_deref().ok_or_else(|| {
                ApiError::conflict("this installation cannot seal a drain's secrets")
            })?;
        Some(
            sealer
                .seal_str(&Value::Object(secrets).to_string(), &aad(&id))
                .map_err(|_| ApiError::internal())?,
        )
    };
    // A durable drain starts with the lines stored from now on (`last_xid`'s default): those of
    // every transaction that has not finished.
    let row = sqlx::query(
        "INSERT INTO p_logs.drains (id, workspace_id, name, kind, config, filters, labels, mode,
                                    cursor_ts, cursor_id, created_by, secrets_sealed)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now(), '', $9, $10)
         ON CONFLICT (workspace_id, name) DO NOTHING
         RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(name)
    .bind(&body.kind)
    .bind(&config)
    .bind(serde_json::to_value(&body.filters).unwrap_or_default())
    .bind(&body.labels)
    .bind(&body.mode)
    .bind(p.account().map(|a| a.to_string()))
    .bind(ciphertext)
    .fetch_optional(&deps.pool)
    .await
    .map_err(crate::api)?
    .ok_or_else(|| ApiError::conflict(format!("a drain named {name:?} exists")))?;
    deps.drains.forget(access.workspace);
    Ok((StatusCode::CREATED, Json(view(&row).map_err(crate::api)?)))
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = manager(&deps, &p).await?;
    let gone = sqlx::query("DELETE FROM p_logs.drains WHERE id = $1 AND workspace_id = $2")
        .bind(&id)
        .bind(access.workspace.to_string())
        .execute(&deps.pool)
        .await
        .map_err(crate::api)?
        .rows_affected();
    if gone == 0 {
        return Err(OneError::not_found("drain").into());
    }
    deps.drains.forget(access.workspace);
    Ok(StatusCode::NO_CONTENT)
}

async fn load(deps: &Deps, workspace: WorkspaceId, id: &str) -> ApiResult<Drain> {
    let row = sqlx::query("SELECT * FROM p_logs.drains WHERE id = $1 AND workspace_id = $2")
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(crate::api)?
        .ok_or_else(|| ApiError::from(OneError::not_found("drain")))?;
    Drain::from_row(&row).map_err(crate::api)
}

async fn test(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = manager(&deps, &p).await?;
    let drain = load(&deps, access.workspace, &id).await?;
    let kind = deps
        .drains
        .kinds
        .get(&drain.kind)
        .ok_or_else(|| ApiError::conflict("this drain's kind is not installed"))?;
    let config = drain
        .config(deps.drains.sealer.as_deref())
        .map_err(ApiError::conflict)?;
    Ok(Json(match kind.test(&config).await {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }))
}

async fn resume(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = manager(&deps, &p).await?;
    let drain = load(&deps, access.workspace, &id).await?;
    sqlx::query(
        "UPDATE p_logs.drains SET paused_at = NULL, failing_since = NULL, last_error = NULL,
                updated_at = now() WHERE id = $1",
    )
    .bind(&drain.id)
    .execute(&deps.pool)
    .await
    .map_err(crate::api)?;
    deps.drains.forget(access.workspace);
    Ok(StatusCode::NO_CONTENT)
}

// ── durable delivery ────────────────────────────────────────────────────────

/// What a durable drain reads of a workspace's lines, after its filters (`$1` to `$6`).
const KEPT: &str = "SELECT id, ts, xid::text AS xid_text, level, source, message, attributes,
            project_id, environment_id, resource_id, process_key, release_id, node_id
       FROM p_logs.lines
      WHERE workspace_id = $1 AND message IS NOT NULL
        AND (cardinality($2::text[]) = 0 OR project_id = ANY($2))
        AND (cardinality($3::text[]) = 0 OR environment_id = ANY($3))
        AND (cardinality($4::text[]) = 0 OR resource_id = ANY($4))
        AND (cardinality($5::text[]) = 0 OR source = ANY($5))
        AND ($6::smallint IS NULL OR level_rank >= $6)";

/// The next `$7` lines after `(xid $10, ts $8, id $9)`, in the order they were stored. As for the
/// outbox ([`ever_one_db::read_after`]), only transactions below this snapshot's `xmin` are read:
/// each has finished, and any other still to commit has an xid at or above it. `ORDER BY` names
/// the table's columns: as text, `10` sorts before `9`.
const NEXT_STORED: &str = "AND xid >= $10::xid8
        AND (xid, ts, id) > ($10::xid8, coalesce($8, '-infinity'::timestamptz), $9)
        AND xid < pg_snapshot_xmin(pg_current_snapshot())
      ORDER BY lines.xid, lines.ts, lines.id LIMIT $7";

/// The next `$7` of the lines stored before `lines.xid`, by time after `($8, $9)`.
const NEXT_BEFORE_XID: &str = "AND xid IS NULL AND (ts, id) > ($8, $9)
      ORDER BY lines.ts, lines.id LIMIT $7";

/// Where a durable drain is: the last line it was handed, in the order lines are stored. A line's
/// `ts` is the clock of the server that wrote it, so lines are not stored in its order; inside one
/// transaction (a batch) they are read by it.
///
/// A position ahead of this database's transactions (restored from a dump, or moved by logical
/// replication) fails the drain, as it does an event consumer: the steps are on
/// [`ever_one_db::cursor_ahead`]. The drains catch up before the dump too, and after the restore,
/// before anything starts, every line and drain goes back to before `lines.xid`:
///
/// ```sql
/// UPDATE p_logs.lines SET xid = NULL WHERE xid IS NOT NULL;
/// UPDATE p_logs.drains SET last_xid = NULL, failing_since = NULL, last_error = NULL;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
struct Position {
    /// The transaction that stored it (`xid8`, as text). `None`: the drain has lines stored before
    /// `lines.xid` to finish.
    xid: Option<String>,
    /// Its time. `None`: before every line of the transaction.
    ts: Option<OffsetDateTime>,
    /// Its id.
    id: String,
}

impl Position {
    /// Where the drain of `r` is.
    fn of_drain(r: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        let xid: Option<String> = r.try_get("last_xid_text")?;
        let (ts, id) = if xid.is_some() {
            ("last_ts", "last_id")
        } else {
            ("cursor_ts", "cursor_id")
        };
        Ok(Self {
            xid,
            ts: r.try_get(ts)?,
            id: r.try_get::<Option<String>, _>(id)?.unwrap_or_default(),
        })
    }

    /// The position of the line of `r`.
    fn of_line(r: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            xid: r.try_get("xid_text")?,
            ts: Some(r.try_get("ts")?),
            id: r.try_get("id")?,
        })
    }

    /// The next lines `drain` sends, [`BATCH`] at most.
    async fn next_lines(
        &self,
        pool: &sqlx::PgPool,
        drain: &Drain,
    ) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
        let f = &drain.filters;
        let next = match self.xid {
            Some(_) => NEXT_STORED,
            None => NEXT_BEFORE_XID,
        };
        let sql = format!("{KEPT} {next}");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&drain.workspace)
            .bind(&f.projects)
            .bind(&f.environments)
            .bind(&f.resources)
            .bind(&f.sources)
            .bind(f.min_rank())
            .bind(BATCH)
            .bind(self.ts)
            .bind(&self.id);
        if let Some(xid) = &self.xid {
            query = query.bind(xid);
        }
        query.fetch_all(pool).await
    }
}

/// Moves `drain` to `last` once its destination took `records`. The latest time it was sent is
/// kept beside it, where a version of the server from before [`Position`] goes on from.
async fn delivered(
    pool: &sqlx::PgPool,
    drain: &Drain,
    last: &Position,
    records: &[DrainRecord],
) -> Result<(), sqlx::Error> {
    let latest = records.iter().map(|r| (r.timestamp, r.id.as_str())).max();
    let (latest_ts, latest_id) = latest.unzip();
    sqlx::query(
        "UPDATE p_logs.drains
            SET last_xid = $2::xid8, last_ts = $3, last_id = $4,
                cursor_ts = CASE WHEN (cursor_ts, cursor_id) < ($5, $6) THEN $5 ELSE cursor_ts END,
                cursor_id = CASE WHEN (cursor_ts, cursor_id) < ($5, $6) THEN $6 ELSE cursor_id END,
                delivered = delivered + $7, failing_since = NULL, last_error = NULL,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(&drain.id)
    .bind(&last.xid)
    .bind(last.ts)
    .bind(&last.id)
    .bind(latest_ts)
    .bind(latest_id)
    .bind(i64::try_from(records.len()).unwrap_or(i64::MAX))
    .execute(pool)
    .await?;
    Ok(())
}

/// Nothing is left after `at`: a drain that finished the lines stored before `lines.xid` goes on
/// with those stored since.
async fn nothing_left(
    deps: &Deps,
    drain: &Drain,
    state: &mut DeliverState,
    now: OffsetDateTime,
    at: Position,
) -> StepResult {
    let transient = |e: sqlx::Error| StepError::transient(e.to_string());
    let Some(xid) = at.xid else {
        sqlx::query(
            "UPDATE p_logs.drains SET last_xid = '0', last_ts = NULL, last_id = NULL WHERE id = $1",
        )
        .bind(&drain.id)
        .execute(&deps.pool)
        .await
        .map_err(transient)?;
        return Ok(Flow::next("deliver"));
    };
    let cursor = ever_one_db::ConsumerCursor { xid, id: at.id };
    let mut conn = deps.pool.acquire().await.map_err(transient)?;
    let ahead = ever_one_db::cursor_ahead(&mut conn, &cursor)
        .await
        .map_err(|e| StepError::transient(e.to_string()))?;
    drop(conn);
    if ahead {
        let why = "this drain's position is ahead of the database (was it restored from a dump?): \
                   the installation's operator has to reset it";
        return failed(deps, drain, state, now, &DrainError::Permanent(why.into())).await;
    }
    Flow::done(&json!({ "delivered": 0 }))
}

/// The program's memory: its drain and how many sends in a row failed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct DeliverState {
    drain: String,
    #[serde(default)]
    failures: u32,
}

/// `logs.drains.deliver`: one drain's lines after its cursor, until it is caught up.
pub(crate) struct Deliver(pub(crate) Deps);

/// The wait before the next try after `failures` failures in a row: 2 s doubling, at most
/// 10 minutes.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs(2_u64.saturating_mul(1 << failures.min(9))).min(Duration::from_mins(10))
}

#[async_trait]
impl Program for Deliver {
    const KIND: &'static str = "logs.drains.deliver";
    type State = DeliverState;

    fn spec(&self) -> Spec {
        Spec {
            start: "deliver",
            group: Some("logs-drain"),
            on_conflict: OnConflict::Refuse,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut DeliverState) -> StepResult {
        let deps = &self.0;
        let now = cx.now();
        let transient = |e: sqlx::Error| StepError::transient(e.to_string());
        let Some(row) = sqlx::query(
            "SELECT *, last_xid::text AS last_xid_text FROM p_logs.drains
              WHERE id = $1 AND mode = 'durable' AND paused_at IS NULL",
        )
        .bind(&state.drain)
        .fetch_optional(&deps.pool)
        .await
        .map_err(transient)?
        else {
            return Flow::done(&json!({ "stopped": "gone or paused" }));
        };
        let drain = Drain::from_row(&row).map_err(transient)?;
        let at = Position::of_drain(&row).map_err(transient)?;
        let Some(kind) = deps.drains.kinds.get(&drain.kind) else {
            return Flow::done(&json!({ "stopped": "kind not installed" }));
        };
        let rows = at.next_lines(&deps.pool, &drain).await.map_err(transient)?;
        let Some(last) = rows.last() else {
            return nothing_left(deps, &drain, state, now, at).await;
        };
        let last = Position::of_line(last).map_err(transient)?;
        let mut records = Vec::with_capacity(rows.len());
        for r in &rows {
            records.push(stored_record(&drain, r).map_err(transient)?);
        }
        let sent = match drain.config(deps.drains.sealer.as_deref()) {
            Ok(config) => kind.send(&config, &records).await,
            Err(why) => Err(DrainError::Permanent(why)),
        };
        match sent {
            Ok(()) => {
                delivered(&deps.pool, &drain, &last, &records)
                    .await
                    .map_err(transient)?;
                state.failures = 0;
                let read_to_the_end = i64::try_from(rows.len()).unwrap_or(0) < BATCH;
                if read_to_the_end && last.xid.is_some() {
                    Flow::done(&json!({ "caught_up": true }))
                } else {
                    Ok(Flow::next("deliver"))
                }
            }
            Err(e) => failed(deps, &drain, state, now, &e).await,
        }
    }
}

/// Records a failed send; pauses a drain that has failed for [`PAUSE_AFTER`].
async fn failed(
    deps: &Deps,
    drain: &Drain,
    state: &mut DeliverState,
    now: OffsetDateTime,
    e: &DrainError,
) -> StepResult {
    let transient = |e: sqlx::Error| StepError::transient(e.to_string());
    let since: OffsetDateTime = sqlx::query_scalar(
        "UPDATE p_logs.drains SET failing_since = coalesce(failing_since, $2), last_error = $3,
                updated_at = now()
          WHERE id = $1 RETURNING failing_since",
    )
    .bind(&drain.id)
    .bind(now)
    .bind(e.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(transient)?;
    if now - since >= PAUSE_AFTER {
        let mut tx = deps.pool.begin().await.map_err(transient)?;
        sqlx::query("UPDATE p_logs.drains SET paused_at = $2 WHERE id = $1")
            .bind(&drain.id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(transient)?;
        ever_one_db::OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("logs:{}", drain.workspace),
                "logs.drain_paused",
                json!({ "drain": drain.id, "name": drain.name, "error": e.to_string() }),
            ),
        )
        .await
        .map_err(|e| StepError::transient(e.to_string()))?;
        tx.commit().await.map_err(transient)?;
        return Flow::done(&json!({ "paused": true }));
    }
    let wait = backoff(state.failures);
    state.failures = state.failures.saturating_add(1);
    Ok(Flow::sleep(now, wait))
}

/// A stored line as `drain` receives it.
fn stored_record(drain: &Drain, r: &sqlx::postgres::PgRow) -> Result<DrainRecord, sqlx::Error> {
    let project: String = r.try_get("project_id")?;
    let environment: Option<String> = r.try_get("environment_id")?;
    let resource: Option<String> = r.try_get("resource_id")?;
    let process: Option<String> = r.try_get("process_key")?;
    let release: Option<String> = r.try_get("release_id")?;
    let node: Option<String> = r.try_get("node_id")?;
    Ok(DrainRecord {
        id: r.try_get("id")?,
        timestamp: r.try_get("ts")?,
        level: r.try_get("level")?,
        source: r.try_get("source")?,
        message: r.try_get("message")?,
        labels: drain.labels([
            ("workspace", Some(drain.workspace.as_str())),
            ("project", Some(project.as_str())),
            ("environment", environment.as_deref()),
            ("resource", resource.as_deref()),
            ("process", process_of(process.as_deref())),
            ("release", release.as_deref()),
            ("node", node.as_deref()),
        ]),
        attributes: r.try_get("attributes")?,
    })
}

/// `logs.drains` (every minute): a delivery for every durable drain that is not paused, and the
/// best-effort drops written down.
pub(crate) struct Tick(pub(crate) Deps);

#[async_trait]
impl JobHandler for Tick {
    fn kind(&self) -> &'static str {
        TICK_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match tick(&self.0).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

async fn tick(deps: &Deps) -> Result<(), OneError> {
    for (drain, n) in deps.drains.take_dropped() {
        sqlx::query("UPDATE p_logs.drains SET dropped = dropped + $2 WHERE id = $1")
            .bind(&drain)
            .bind(i64::try_from(n).unwrap_or(i64::MAX))
            .execute(&deps.pool)
            .await
            .map_err(crate::pg)?;
    }
    let Some(programs) = &deps.drains.programs else {
        return Ok(());
    };
    let rows = sqlx::query(
        "SELECT id, workspace_id FROM p_logs.drains WHERE mode = 'durable' AND paused_at IS NULL",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    for row in rows {
        let id: String = row.try_get("id").map_err(crate::pg)?;
        let workspace: String = row.try_get("workspace_id").map_err(crate::pg)?;
        let mut tx = deps.pool.begin().await.map_err(crate::pg)?;
        let started = programs
            .start::<Deliver>(
                &mut tx,
                Some(&id),
                &DeliverState {
                    drain: id.clone(),
                    failures: 0,
                },
                ever_one_programs::StartOptions {
                    workspace: workspace.parse().ok(),
                    created_by: None,
                    on_conflict: None,
                },
            )
            .await;
        match started {
            Ok(_) => tx.commit().await.map_err(crate::pg)?,
            // A delivery for this drain is running: it carries on.
            Err(OneError::Conflict(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ── best effort ─────────────────────────────────────────────────────────────

/// The drains machinery the plugin holds: the kinds, the programs, the best-effort queues and a
/// short-lived cache of each workspace's best-effort drains.
#[derive(Clone, Default)]
pub(crate) struct Drains {
    pub(crate) kinds: LogDrains,
    pub(crate) programs: Option<ever_one_programs::Starter>,
    /// What seals a drain's secrets.
    pub(crate) sealer: Option<Arc<ever_one_crypto::Sealer>>,
    queues: Arc<Mutex<HashMap<String, Queue>>>,
    cache: Arc<Mutex<Cached>>,
}

/// Each workspace's best-effort drains, and when they were read.
type Cached = HashMap<WorkspaceId, (std::time::Instant, Vec<Drain>)>;

#[derive(Clone)]
struct Queue {
    tx: tokio::sync::mpsc::Sender<DrainRecord>,
    dropped: Arc<AtomicU64>,
}

/// How long a workspace's best-effort drains are remembered.
const CACHE_FOR: Duration = Duration::from_secs(30);

impl Drains {
    /// The kinds and the program starter.
    pub(crate) fn new(
        kinds: LogDrains,
        programs: Option<ever_one_programs::Starter>,
        sealer: Option<Arc<ever_one_crypto::Sealer>>,
    ) -> Self {
        Self {
            kinds,
            programs,
            sealer,
            ..Self::default()
        }
    }

    fn forget(&self, workspace: WorkspaceId) {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&workspace);
    }

    fn take_dropped(&self) -> Vec<(String, u64)> {
        self.queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, q)| (id.clone(), q.dropped.swap(0, Ordering::Relaxed)))
            .filter(|(_, n)| *n > 0)
            .collect()
    }

    async fn best_effort(&self, pool: &sqlx::PgPool, workspace: WorkspaceId) -> Vec<Drain> {
        if let Some((at, drains)) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&workspace)
            && at.elapsed() < CACHE_FOR
        {
            return drains.clone();
        }
        let drains = sqlx::query(
            "SELECT * FROM p_logs.drains
              WHERE workspace_id = $1 AND mode = 'best_effort' AND paused_at IS NULL",
        )
        .bind(workspace.to_string())
        .fetch_all(pool)
        .await
        .map(|rows| {
            rows.iter()
                .filter_map(|r| Drain::from_row(r).ok())
                .collect()
        })
        .unwrap_or_default();
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(workspace, (std::time::Instant::now(), Vec::clone(&drains)));
        drains
    }

    /// The queue of `drain`, its sender started the first time.
    fn queue(&self, drain: &Drain) -> Queue {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(q) = queues.get(&drain.id)
            && !q.tx.is_closed()
        {
            return q.clone();
        }
        let (tx, rx) = tokio::sync::mpsc::channel(QUEUE);
        let queue = Queue {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        queues.insert(drain.id.clone(), queue.clone());
        tokio::spawn(send_loop(
            self.kinds.clone(),
            drain.clone(),
            drain.config(self.sealer.as_deref()),
            rx,
            queue.dropped.clone(),
        ));
        queue
    }

    /// Hands a batch of hosting entries to the workspace's best-effort drains (before the body
    /// rules: a best-effort drain gets what was sent).
    pub(crate) async fn feed(
        &self,
        pool: &sqlx::PgPool,
        workspace: WorkspaceId,
        project_id: &str,
        entries: &[LogEntry],
    ) {
        let drains = self.best_effort(pool, workspace).await;
        for drain in drains {
            let queue = self.queue(&drain);
            for e in entries {
                let resource = e.hosting.resource_id.as_deref().unwrap_or("");
                if !drain
                    .filters
                    .keeps(project_id, e.env.as_deref(), resource, e)
                {
                    continue;
                }
                let record = DrainRecord {
                    id: ulid::Ulid::new().to_string().to_lowercase(),
                    timestamp: e.timestamp,
                    level: e.level.as_str().to_owned(),
                    source: e.source.as_str().to_owned(),
                    message: e.message.clone(),
                    labels: drain.labels([
                        ("workspace", Some(drain.workspace.as_str())),
                        ("project", Some(project_id)),
                        ("environment", e.env.as_deref()),
                        ("resource", Some(resource)),
                        ("process", process_of(e.hosting.process_key.as_deref())),
                        ("release", e.hosting.release_id.as_deref()),
                        ("node", e.hosting.node_id.as_deref()),
                    ]),
                    attributes: e
                        .attributes
                        .as_ref()
                        .and_then(|a| serde_json::to_value(a).ok()),
                };
                if queue.tx.try_send(record).is_err() {
                    queue.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// Sends a best-effort drain's queue a batch at a time; what the destination refuses is dropped
/// and counted.
async fn send_loop(
    kinds: LogDrains,
    drain: Drain,
    config: Result<Value, String>,
    mut rx: tokio::sync::mpsc::Receiver<DrainRecord>,
    dropped: Arc<AtomicU64>,
) {
    let max = usize::try_from(BATCH).unwrap_or(500);
    let mut batch = Vec::with_capacity(max);
    while rx.recv_many(&mut batch, max).await > 0 {
        let sent = match (kinds.get(&drain.kind), &config) {
            (Some(kind), Ok(config)) => kind.send(config, &batch).await.is_ok(),
            _ => false,
        };
        if !sent {
            dropped.fetch_add(
                u64::try_from(batch.len()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        batch.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Filters, backoff, process_of};

    #[test]
    fn filters_check_their_values() {
        let ok: Filters = serde_json::from_value(
            serde_json::json!({ "min_level": "warn", "sources": ["runtime"] }),
        )
        .unwrap();
        assert!(ok.check().is_ok());
        assert_eq!(ok.min_rank(), Some(30));
        let bad: Filters =
            serde_json::from_value(serde_json::json!({ "min_level": "loud" })).unwrap();
        assert!(bad.check().is_err());
        assert!(serde_json::from_value::<Filters>(serde_json::json!({ "colour": "red" })).is_err());
    }

    #[test]
    fn retries_back_off_to_ten_minutes() {
        assert_eq!(backoff(0), Duration::from_secs(2));
        assert_eq!(backoff(1), Duration::from_secs(4));
        assert_eq!(backoff(30), Duration::from_mins(10));
        assert_eq!(process_of(Some("web/2")), Some("web"));
        assert_eq!(process_of(None), None);
    }
}
