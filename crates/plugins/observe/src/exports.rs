//! Metric exports (spec 037 / H16 decision 22): a workspace's minutes pushed every
//! minute to a destination of its own through a [`MetricPushers`] kind.
//!
//! - An export (`p_observe.exports`) has a kind and its config, a secret (sealed), and filters
//!   (series names, resources).
//! - The program `observe.export` (one per export at a time) pushes the minute after
//!   `last_pushed_bucket` once it has settled ([`SETTLE`] after its end, so the nodes' aggregates
//!   are in), and moves the cursor only after the destination took it: a receiver outage resumes
//!   with the first minute it missed and no minute is pushed twice once taken. Minutes without
//!   data move the cursor without a push. A failure is retried with back-off; after
//!   [`PAUSE_AFTER`] of failures the export is disabled with an `observe.export_paused` event.
//! - The job `observe.exports` (every minute) starts the program for every enabled export.
//!
//! A minute is read back from the store as its mean, lowest, highest and last value per series
//! (four queries per series name); the export does not carry the sample count.
//!
//! Managing exports needs `observe:manage` (an admin's verb): an export sends a workspace's
//! metrics away.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get, routing::post};
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_metrics_api::{
    Agg, Aggregate, Matcher, MetricBatch, MetricQuery, MetricSample, MetricsStore, PushTarget,
    batch::minute_of,
};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use ever_one_tenancy::Access;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Deps;

/// An export that has failed this long is disabled.
pub(crate) const PAUSE_AFTER: time::Duration = time::Duration::hours(24);
/// How long after its end a minute is pushed: the nodes ship a minute just after it ends.
pub(crate) const SETTLE: time::Duration = time::Duration::minutes(1);
/// The job that starts the exports' programs.
pub(crate) const TICK_JOB: &str = "observe.exports";

/// Which series an export sends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filters {
    /// Series names (all when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    series: Vec<String>,
    /// Resources (`resource` label; all when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resources: Vec<String>,
}

impl Filters {
    fn check(&self) -> Result<(), String> {
        if let Some(name) = self.series.iter().find(|n| {
            ever_one_metrics_api::catalogue::series(n).is_none()
                && !ever_one_metrics_api::catalogue::is_app_series(n)
        }) {
            return Err(format!("unknown series {name:?}"));
        }
        if self.series.len() > 200 || self.resources.len() > 200 {
            return Err("at most 200 series and 200 resources".into());
        }
        Ok(())
    }

    fn keeps(&self, name: &str, labels: &BTreeMap<String, String>) -> bool {
        (self.series.is_empty() || self.series.iter().any(|s| s == name))
            && (self.resources.is_empty()
                || labels
                    .get("resource")
                    .is_some_and(|r| self.resources.iter().any(|x| x == r)))
    }
}

/// An export as stored.
#[derive(Debug, Clone)]
pub(crate) struct Export {
    id: String,
    workspace: String,
    name: String,
    kind: String,
    config: Value,
    filters: Filters,
    secret_sealed: Option<String>,
    last_pushed: Option<OffsetDateTime>,
}

/// The associated data an export's secret is sealed with.
fn aad(id: &str) -> String {
    format!("observe-exports:{id}")
}

impl Export {
    fn from_row(r: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            workspace: r.try_get("workspace_id")?,
            name: r.try_get("name")?,
            kind: r.try_get("kind")?,
            config: r.try_get("config")?,
            filters: serde_json::from_value(r.try_get("filters")?).unwrap_or_default(),
            secret_sealed: r.try_get("secret_sealed")?,
            last_pushed: r.try_get("last_pushed_bucket")?,
        })
    }

    /// Where the pusher sends: the config and the opened secret.
    fn target(&self, sealer: Option<&ever_one_crypto::Sealer>) -> Result<PushTarget, String> {
        let secret = match &self.secret_sealed {
            None => None,
            Some(ciphertext) => Some(
                sealer
                    .ok_or("this installation cannot open the export's secret")?
                    .open_str(ciphertext, &aad(&self.id))
                    .map_err(|e| format!("the export's secret does not open: {e}"))?,
            ),
        };
        Ok(PushTarget {
            id: self.id.clone(),
            config: self.config.clone(),
            secret,
        })
    }
}

// ── the REST surface ────────────────────────────────────────────────────────

/// An export to create.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewExport {
    name: String,
    kind: String,
    config: Value,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    filters: Filters,
}

/// The routes, under `/v1/observe`.
pub(crate) fn routes() -> Router<Deps> {
    Router::new()
        .route("/exports", get(list).post(create))
        .route("/exports/{id}", axum::routing::delete(remove))
        .route("/exports/{id}/test", post(test))
        .route("/exports/{id}/resume", post(resume))
}

async fn manager(deps: &Deps, p: &ever_one_core::Principal) -> ApiResult<Access> {
    Ok(Access::require_anywhere(&deps.pool, &deps.tenancy, p, "observe:manage").await?)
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
        "config": r.try_get::<Value, _>("config")?,
        "has_secret": r.try_get::<Option<String>, _>("secret_sealed")?.is_some(),
        "filters": r.try_get::<Value, _>("filters")?,
        "last_pushed_bucket": at("last_pushed_bucket")?,
        "pushed": r.try_get::<i64, _>("pushed")?,
        "failing_since": at("failing_since")?,
        "last_error": r.try_get::<Option<String>, _>("last_error")?,
        "enabled": r.try_get::<bool, _>("enabled")?,
    }))
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let access = manager(&deps, &p).await?;
    let rows = sqlx::query("SELECT * FROM p_observe.exports WHERE workspace_id = $1 ORDER BY name")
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
    Json(body): Json<NewExport>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let access = manager(&deps, &p).await?;
    let name = body.name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(ApiError::invalid("an export's name is 1 to 64 characters"));
    }
    let kind = deps
        .pushers
        .get(&body.kind)
        .ok_or_else(|| ApiError::invalid(format!("no export kind {:?}", body.kind)))?;
    kind.validate(&body.config).map_err(ApiError::invalid)?;
    body.filters.check().map_err(ApiError::invalid)?;
    let id = format!("mex_{}", ulid::Ulid::new().to_string().to_lowercase());
    let ciphertext = match body.secret.as_deref().filter(|s| !s.is_empty()) {
        None => None,
        Some(secret) => {
            let sealer = deps.sealer.as_deref().ok_or_else(|| {
                ApiError::conflict("this installation cannot seal an export's secret")
            })?;
            Some(
                sealer
                    .seal_str(secret, &aad(&id))
                    .map_err(|_| ApiError::internal())?,
            )
        }
    };
    let row = sqlx::query(
        "INSERT INTO p_observe.exports (id, workspace_id, name, kind, config, secret_sealed,
                                        filters, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (workspace_id, name) DO NOTHING
         RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(name)
    .bind(&body.kind)
    .bind(&body.config)
    .bind(ciphertext)
    .bind(serde_json::to_value(&body.filters).unwrap_or_default())
    .bind(p.account().map(|a| a.to_string()))
    .fetch_optional(&deps.pool)
    .await
    .map_err(crate::api)?
    .ok_or_else(|| ApiError::conflict(format!("an export named {name:?} exists")))?;
    Ok((StatusCode::CREATED, Json(view(&row).map_err(crate::api)?)))
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = manager(&deps, &p).await?;
    let gone = sqlx::query("DELETE FROM p_observe.exports WHERE id = $1 AND workspace_id = $2")
        .bind(&id)
        .bind(access.workspace.to_string())
        .execute(&deps.pool)
        .await
        .map_err(crate::api)?
        .rows_affected();
    if gone == 0 {
        return Err(OneError::not_found("export").into());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn load(deps: &Deps, workspace: WorkspaceId, id: &str) -> ApiResult<Export> {
    let row = sqlx::query("SELECT * FROM p_observe.exports WHERE id = $1 AND workspace_id = $2")
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(crate::api)?
        .ok_or_else(|| ApiError::from(OneError::not_found("export")))?;
    Export::from_row(&row).map_err(crate::api)
}

async fn test(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = manager(&deps, &p).await?;
    let export = load(&deps, access.workspace, &id).await?;
    let kind = deps
        .pushers
        .get(&export.kind)
        .ok_or_else(|| ApiError::conflict("this export's kind is not installed"))?;
    let target = export
        .target(deps.sealer.as_deref())
        .map_err(ApiError::conflict)?;
    Ok(Json(match kind.test(&target).await {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }))
}

/// Turns a disabled export back on; it carries on from the newest minute, not the gap.
async fn resume(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = manager(&deps, &p).await?;
    let export = load(&deps, access.workspace, &id).await?;
    sqlx::query(
        "UPDATE p_observe.exports SET enabled = true, failing_since = NULL, last_error = NULL,
                last_pushed_bucket = NULL, updated_at = now() WHERE id = $1",
    )
    .bind(&export.id)
    .execute(&deps.pool)
    .await
    .map_err(crate::api)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── pushing ─────────────────────────────────────────────────────────────────

/// One minute of `workspace`'s series that pass `filters`, read back from `store`.
///
/// # Errors
/// The store's failures.
pub(crate) async fn minute(
    store: &dyn MetricsStore,
    workspace: WorkspaceId,
    filters: &Filters,
    at: OffsetDateTime,
) -> Result<Vec<MetricSample>, OneError> {
    // Each name's label keys, so a group is one series.
    let mut names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for s in store.series(workspace, None, &[]).await? {
        if filters.keeps(&s.name, &s.labels) {
            names
                .entry(s.name)
                .or_default()
                .extend(s.labels.into_keys());
        }
    }
    let mut out = Vec::new();
    for (name, keys) in names {
        let matchers: Vec<Matcher> = match filters.resources.as_slice() {
            [one] => vec![Matcher::eq("resource", one)],
            _ => Vec::new(),
        };
        let mut values: BTreeMap<BTreeMap<String, String>, [f64; 4]> = BTreeMap::new();
        for (i, agg) in [Agg::Avg, Agg::Min, Agg::Max, Agg::Last]
            .into_iter()
            .enumerate()
        {
            let query = MetricQuery {
                workspace,
                series: name.clone(),
                matchers: matchers.clone(),
                from: at,
                to: at + time::Duration::minutes(1),
                step: Some(60),
                agg,
                group_by: keys.iter().cloned().collect(),
            };
            for series in store.query(&query).await?.series {
                if let Some(point) = series.points.first() {
                    values.entry(series.labels).or_insert([f64::NAN; 4])[i] = point.value;
                }
            }
        }
        for (labels, [avg, min, max, last]) in values {
            let value = Aggregate {
                avg,
                min,
                max,
                last,
                count: 1,
            };
            if value.is_sound() && filters.keeps(&name, &labels) {
                out.push(MetricSample {
                    workspace,
                    name: name.clone(),
                    labels,
                    value,
                });
            }
        }
    }
    Ok(out)
}

/// The program's memory: its export and how many pushes in a row failed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ExportState {
    export: String,
    #[serde(default)]
    failures: u32,
}

/// `observe.export`: one export's settled minutes after its cursor, until it is caught up.
pub(crate) struct Push(pub(crate) Deps);

/// The wait before the next try after `failures` failures in a row: 5 s doubling, at most
/// 10 minutes.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs(5_u64.saturating_mul(1 << failures.min(8))).min(Duration::from_mins(10))
}

#[async_trait]
impl Program for Push {
    const KIND: &'static str = "observe.export";
    type State = ExportState;

    fn spec(&self) -> Spec {
        Spec {
            start: "push",
            group: Some("observe-export"),
            on_conflict: OnConflict::Refuse,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut ExportState) -> StepResult {
        let deps = &self.0;
        let now = cx.now();
        let transient = |e: sqlx::Error| StepError::transient(e.to_string());
        let Some(row) = sqlx::query("SELECT * FROM p_observe.exports WHERE id = $1 AND enabled")
            .bind(&state.export)
            .fetch_optional(&deps.pool)
            .await
            .map_err(transient)?
        else {
            return Flow::done(&json!({ "stopped": "gone or disabled" }));
        };
        let export = Export::from_row(&row).map_err(transient)?;
        let (Some(pusher), Some(store)) = (deps.pushers.get(&export.kind), deps.stores.get())
        else {
            return Flow::done(&json!({ "stopped": "kind or store not installed" }));
        };
        let newest = minute_of(now) - time::Duration::minutes(1) - SETTLE;
        // A new export starts with the newest settled minute.
        let bucket = export
            .last_pushed
            .map_or(newest, |last| last + time::Duration::minutes(1));
        if bucket > newest {
            return Flow::done(&json!({ "caught_up": true }));
        }
        let Ok(workspace) = export.workspace.parse::<WorkspaceId>() else {
            return Flow::done(&json!({ "stopped": "no workspace" }));
        };
        let sent = match minute(store.as_ref(), workspace, &export.filters, bucket).await {
            Err(e) => Err(e),
            Ok(samples) if samples.is_empty() => Ok(0),
            Ok(samples) => {
                let batch = MetricBatch {
                    node: None,
                    at: bucket,
                    samples,
                };
                match export.target(deps.sealer.as_deref()) {
                    Ok(target) => pusher
                        .push(&target, &batch)
                        .await
                        .map(|()| batch.samples.len()),
                    Err(why) => Err(OneError::invalid(why)),
                }
            }
        };
        match sent {
            Ok(n) => {
                sqlx::query(
                    "UPDATE p_observe.exports SET last_pushed_bucket = $2, pushed = pushed + $3,
                            failing_since = NULL, last_error = NULL, updated_at = now()
                      WHERE id = $1",
                )
                .bind(&export.id)
                .bind(bucket)
                .bind(i64::try_from(n).unwrap_or(i64::MAX))
                .execute(&deps.pool)
                .await
                .map_err(transient)?;
                state.failures = 0;
                Ok(Flow::next("push"))
            }
            Err(e) => failed(deps, &export, state, now, &e).await,
        }
    }
}

/// Records a failed push; disables an export that has failed for [`PAUSE_AFTER`].
async fn failed(
    deps: &Deps,
    export: &Export,
    state: &mut ExportState,
    now: OffsetDateTime,
    e: &OneError,
) -> StepResult {
    let transient = |e: sqlx::Error| StepError::transient(e.to_string());
    let since: OffsetDateTime = sqlx::query_scalar(
        "UPDATE p_observe.exports SET failing_since = coalesce(failing_since, $2),
                last_error = $3, updated_at = now()
          WHERE id = $1 RETURNING failing_since",
    )
    .bind(&export.id)
    .bind(now)
    .bind(e.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(transient)?;
    if now - since >= PAUSE_AFTER {
        let mut tx = deps.pool.begin().await.map_err(transient)?;
        sqlx::query("UPDATE p_observe.exports SET enabled = false WHERE id = $1")
            .bind(&export.id)
            .execute(&mut *tx)
            .await
            .map_err(transient)?;
        ever_one_db::OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("observe:{}", export.workspace),
                "observe.export_paused",
                json!({ "export": export.id, "name": export.name, "error": e.to_string() }),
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

/// `observe.exports` (every minute): a push for every enabled export.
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
    let Some(programs) = &deps.programs else {
        return Ok(());
    };
    let rows = sqlx::query("SELECT id, workspace_id FROM p_observe.exports WHERE enabled")
        .fetch_all(&deps.pool)
        .await
        .map_err(crate::pg)?;
    for row in rows {
        let id: String = row.try_get("id").map_err(crate::pg)?;
        let workspace: String = row.try_get("workspace_id").map_err(crate::pg)?;
        let mut tx = deps.pool.begin().await.map_err(crate::pg)?;
        let started = programs
            .start::<Push>(
                &mut tx,
                Some(&id),
                &ExportState {
                    export: id.clone(),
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
            // A push for this export is running: it carries on.
            Err(OneError::Conflict(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Filters, backoff};

    #[test]
    fn filters_keep_named_series_of_named_resources() {
        let f: Filters = serde_json::from_value(
            serde_json::json!({ "series": ["proc_cpu_percent"], "resources": ["res_1"] }),
        )
        .unwrap();
        let on = |r: &str| BTreeMap::from([("resource".to_owned(), r.to_owned())]);
        assert!(f.keeps("proc_cpu_percent", &on("res_1")));
        assert!(!f.keeps("proc_cpu_percent", &on("res_2")));
        assert!(!f.keeps("proc_pids", &on("res_1")));
        assert!(!f.keeps("proc_cpu_percent", &BTreeMap::new()));
        assert!(Filters::default().keeps("node_load1", &BTreeMap::new()));
        assert!(f.check().is_ok());
        let unknown: Filters =
            serde_json::from_value(serde_json::json!({ "series": ["cpu"] })).unwrap();
        assert!(unknown.check().is_err());
    }

    #[test]
    fn backoff_doubles_up_to_ten_minutes() {
        assert_eq!(backoff(0).as_secs(), 5);
        assert_eq!(backoff(1).as_secs(), 10);
        assert_eq!(backoff(20).as_secs(), 600);
    }
}
