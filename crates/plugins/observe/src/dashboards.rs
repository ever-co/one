//! Dashboards and the metrics query (spec 037 / H16 decisions 23–24).
//!
//! - **Built-in dashboards** are generated from the series catalogue: `node`, `resource`,
//!   `database`, `traffic`, `fleet` and `project` ([`builtin`]). A matcher's value `$node`,
//!   `$resource`, `$project` or `$environment` is a variable the viewer fills in.
//! - **Custom dashboards** (`p_observe.dashboards`) are a [`Definition`]: at most
//!   [`MAX_PANELS`] panels, each a query (series, aggregate, matchers, groups), a view (`line`,
//!   `area`, `bar`, `stat`, `table`) and at most [`MAX_THRESHOLDS`] thresholds; of the workspace
//!   or of one of its projects. A dashboard's export is the body that imports it.
//! - **Rendering** runs every panel's query over a range (the last hour unless given, at most
//!   the store's 400 days) with the variables filled in. A panel whose query fails says why; the
//!   others still render.
//! - Routes: `POST /metrics/query`, `GET /dashboards`, `GET /dashboards/{id}`,
//!   `GET /dashboards/{id}/export` and `POST /dashboards/{id}/render` need `observe:read`;
//!   `POST /dashboards`, `PUT /dashboards/{id}` and `DELETE /dashboards/{id}` need
//!   `observe:write`. A built-in's id is its name (`node`); a custom one's is `dsh_…`.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get, routing::post};
use ever_one_core::WorkspaceId;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_metrics_api::catalogue::{self, Kind, SERIES, SeriesDef, Unit};
use ever_one_metrics_api::{Agg, Matcher, MetricQuery, QueryResult};
use ever_one_tenancy::Access;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use crate::Deps;

/// A dashboard's most panels.
pub const MAX_PANELS: usize = 30;
/// A panel's most thresholds.
pub const MAX_THRESHOLDS: usize = 5;
/// The variables a matcher may name (`$resource`).
pub const VARS: &[&str] = &["node", "resource", "project", "environment"];
/// A range rendered when none is given.
const DEFAULT_RANGE: Duration = Duration::hours(1);

/// How a panel draws its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// Lines over time.
    Line,
    /// Filled lines over time.
    Area,
    /// Bars per step.
    Bar,
    /// The latest value.
    Stat,
    /// One row per series.
    Table,
}

/// How bad crossing a threshold is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Worth a look.
    Warning,
    /// Needs action.
    Critical,
}

/// A line drawn across a panel.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Threshold {
    /// The value.
    pub value: f64,
    /// How bad it is to cross it.
    pub severity: Severity,
}

/// A panel's query: a [`MetricQuery`] without its workspace and range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanelQuery {
    /// The series.
    pub series: String,
    /// How values combine.
    #[serde(default)]
    pub agg: Agg,
    /// Conditions on its labels; a value `$name` is a variable.
    #[serde(default)]
    pub matchers: Vec<Matcher>,
    /// The labels whose values make a group.
    #[serde(default)]
    pub group_by: Vec<String>,
}

impl PanelQuery {
    /// The query over `from..to` in `workspace` with `vars` filled in.
    ///
    /// # Errors
    /// A variable without a value.
    pub fn at(
        &self,
        workspace: WorkspaceId,
        (from, to): (OffsetDateTime, OffsetDateTime),
        step: Option<u32>,
        vars: &BTreeMap<String, String>,
    ) -> Result<MetricQuery, String> {
        let mut matchers = Vec::with_capacity(self.matchers.len());
        for m in &self.matchers {
            let value = match m.value.strip_prefix('$') {
                Some(var) => vars
                    .get(var)
                    .cloned()
                    .ok_or_else(|| format!("the variable `${var}` has no value"))?,
                None => m.value.clone(),
            };
            matchers.push(Matcher {
                label: m.label.clone(),
                op: m.op,
                value,
            });
        }
        Ok(MetricQuery {
            workspace,
            series: self.series.clone(),
            matchers,
            from,
            to,
            step,
            agg: self.agg,
            group_by: self.group_by.clone(),
        })
    }
}

/// One panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    /// Its title.
    pub title: String,
    /// What it shows.
    pub query: PanelQuery,
    /// How.
    pub view: View,
    /// Lines across it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thresholds: Vec<Threshold>,
}

/// A dashboard as it is written, exported and imported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    /// Its name.
    pub name: String,
    /// The variables its matchers name.
    #[serde(default)]
    pub vars: Vec<String>,
    /// Its panels, in order.
    pub panels: Vec<Panel>,
}

impl Definition {
    /// What is wrong with it, the first problem.
    ///
    /// # Errors
    /// A message naming the problem.
    pub fn check(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err("a dashboard's name is 1 to 64 characters".into());
        }
        if self.panels.is_empty() || self.panels.len() > MAX_PANELS {
            return Err(format!("a dashboard has 1 to {MAX_PANELS} panels"));
        }
        let mut seen = BTreeSet::new();
        for var in &self.vars {
            if !VARS.contains(&var.as_str()) || !seen.insert(var.as_str()) {
                return Err(format!(
                    "`{var}` is not a variable (one of {}), or is listed twice",
                    VARS.join(", ")
                ));
            }
        }
        // Any value checks the labels; the store checks values at render.
        let vars: BTreeMap<String, String> = self
            .vars
            .iter()
            .map(|v| (v.clone(), "x".to_owned()))
            .collect();
        let now = OffsetDateTime::now_utc();
        for (i, panel) in self.panels.iter().enumerate() {
            let at = |why: String| format!("panel {} (`{}`): {why}", i + 1, panel.title);
            let title = panel.title.trim();
            if title.is_empty() || title.chars().count() > 120 {
                return Err(at("a title is 1 to 120 characters".into()));
            }
            if panel.thresholds.len() > MAX_THRESHOLDS
                || panel.thresholds.iter().any(|t| !t.value.is_finite())
            {
                return Err(at(format!(
                    "at most {MAX_THRESHOLDS} thresholds, each a finite number"
                )));
            }
            let query = panel
                .query
                .at(WorkspaceId::new(), (now - DEFAULT_RANGE, now), None, &vars)
                .map_err(&at)?;
            query.validate().map_err(|e| at(e.to_string()))?;
        }
        Ok(())
    }
}

// ── built-in dashboards ─────────────────────────────────────────────────────────────────────

fn agg_of(def: &SeriesDef) -> Agg {
    match def.kind {
        Kind::Counter => Agg::Max,
        Kind::Gauge | Kind::Rate => Agg::Avg,
    }
}

fn view_of(def: &SeriesDef) -> View {
    match (def.kind, def.unit) {
        (Kind::Counter, _) => View::Bar,
        (_, Unit::Boolean) => View::Stat,
        _ => View::Line,
    }
}

fn thresholds_of(def: &SeriesDef) -> Vec<Threshold> {
    if def.unit == Unit::Percent {
        vec![
            Threshold {
                value: 80.0,
                severity: Severity::Warning,
            },
            Threshold {
                value: 95.0,
                severity: Severity::Critical,
            },
        ]
    } else {
        Vec::new()
    }
}

/// A catalogue series' panel, matching `matchers` and grouped by those of `group_by` the series
/// has.
fn panel(def: &SeriesDef, matchers: &[(&str, &str)], group_by: &[&str]) -> Panel {
    Panel {
        title: def.help.to_owned(),
        query: PanelQuery {
            series: def.name.to_owned(),
            agg: agg_of(def),
            matchers: matchers.iter().map(|(l, v)| Matcher::eq(l, v)).collect(),
            group_by: group_by
                .iter()
                .filter(|l| catalogue::SCOPE_LABELS.contains(*l) || def.labels.contains(*l))
                .map(|l| (*l).to_owned())
                .collect(),
        },
        view: view_of(def),
        thresholds: thresholds_of(def),
    }
}

/// The catalogue's series starting with one of `prefixes`, in its order.
fn with_prefix(prefixes: &[&str]) -> Vec<&'static SeriesDef> {
    SERIES
        .iter()
        .filter(|s| prefixes.iter().any(|p| s.name.starts_with(p)))
        .collect()
}

/// The catalogue's series named `names`, in that order.
fn named(names: &[&str]) -> Vec<&'static SeriesDef> {
    names.iter().filter_map(|n| catalogue::series(n)).collect()
}

fn definition(name: &str, vars: &[&str], panels: Vec<Panel>) -> Definition {
    Definition {
        name: name.to_owned(),
        vars: vars.iter().map(|v| (*v).to_owned()).collect(),
        panels,
    }
}

/// The built-in dashboards, by id, generated from the catalogue.
#[must_use]
pub fn builtin() -> Vec<(&'static str, Definition)> {
    let node = [("node", "$node")];
    let resource = [("resource", "$resource")];
    let project = [("project", "$project")];
    let mut node_panels: Vec<Panel> = with_prefix(&["node_"])
        .into_iter()
        .map(|d| panel(d, &node, &["mount", "iface"]))
        .collect();
    if let Some(cpu) = catalogue::series("proc_cpu_percent") {
        let mut top = panel(cpu, &node, &["resource", "process"]);
        top.title = "Containers by CPU".into();
        top.view = View::Table;
        node_panels.push(top);
    }
    let resource_panels = with_prefix(&["proc_", "volume_", "edge_"])
        .into_iter()
        .map(|d| panel(d, &resource, &["process", "mount", "status_class", "q"]))
        .collect();
    let database_panels = with_prefix(&["db_", "kv_"])
        .into_iter()
        .map(|d| panel(d, &resource, &[]))
        .collect();
    let traffic_panels = with_prefix(&["edge_"])
        .into_iter()
        .map(|d| panel(d, &resource, &["host", "status_class", "q"]))
        .collect();
    let fleet_panels = named(&[
        "node_cpu_percent",
        "node_memory_used_bytes",
        "node_disk_used_bytes",
        "node_pressure_cpu",
        "node_pressure_memory",
        "node_pressure_io",
    ])
    .into_iter()
    .map(|d| panel(d, &[], &["node"]))
    .collect();
    let project_panels = named(&[
        "proc_cpu_percent",
        "proc_memory_bytes",
        "edge_requests_rate",
        "edge_upstream_errors_rate",
    ])
    .into_iter()
    .map(|d| panel(d, &project, &["resource"]))
    .collect();
    vec![
        ("node", definition("Node", &["node"], node_panels)),
        (
            "resource",
            definition("Resource", &["resource"], resource_panels),
        ),
        (
            "database",
            definition("Database", &["resource"], database_panels),
        ),
        (
            "traffic",
            definition("Traffic", &["resource"], traffic_panels),
        ),
        ("fleet", definition("Fleet", &[], fleet_panels)),
        (
            "project",
            definition("Project", &["project"], project_panels),
        ),
    ]
}

// ── rendering ───────────────────────────────────────────────────────────────────────────────

/// What a render asks.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderAsk {
    /// The variables' values.
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    /// From; an hour before `to` unless given.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub from: Option<OffsetDateTime>,
    /// To; now unless given.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub to: Option<OffsetDateTime>,
    /// The step in seconds; the store's automatic step unless given.
    #[serde(default)]
    pub step: Option<u32>,
}

impl RenderAsk {
    /// The range asked, or the last hour.
    #[must_use]
    pub fn range(&self) -> (OffsetDateTime, OffsetDateTime) {
        let to = self.to.unwrap_or_else(OffsetDateTime::now_utc);
        (self.from.unwrap_or(to - DEFAULT_RANGE), to)
    }
}

/// Every panel of `definition` over `ask`, in `workspace`: each its answer or why there is none.
///
/// # Errors
/// A variable value that is not one (empty, over 128 characters, or with control characters).
pub async fn render(
    store: &dyn ever_one_metrics_api::MetricsStore,
    workspace: WorkspaceId,
    definition: &Definition,
    ask: &RenderAsk,
) -> Result<Vec<Value>, String> {
    if let Some((name, _)) = ask
        .vars
        .iter()
        .find(|(_, v)| v.is_empty() || v.len() > 128 || v.chars().any(char::is_control))
    {
        return Err(format!("the variable `{name}` has no fit value"));
    }
    let range = ask.range();
    let mut out = Vec::with_capacity(definition.panels.len());
    for panel in &definition.panels {
        let answer = match panel.query.at(workspace, range, ask.step, &ask.vars) {
            Err(why) => Err(why),
            Ok(query) => match query.validate() {
                Err(e) => Err(e.to_string()),
                Ok(()) => store.query(&query).await.map_err(|e| e.to_string()),
            },
        };
        let mut view = json!({
            "title": panel.title,
            "view": panel.view,
            "query": panel.query,
            "thresholds": panel.thresholds,
        });
        match answer {
            Ok(result) => {
                view["result"] = serde_json::to_value::<QueryResult>(result).unwrap_or_default();
            }
            Err(why) => view["error"] = Value::from(why),
        }
        out.push(view);
    }
    Ok(out)
}

// ── routes ──────────────────────────────────────────────────────────────────────────────────

pub(crate) fn routes() -> Router<Deps> {
    Router::new()
        .route("/metrics/query", post(query))
        .route("/dashboards", get(list).post(create))
        .route("/dashboards/{id}", get(read).put(update).delete(remove))
        .route("/dashboards/{id}/export", get(export))
        .route("/dashboards/{id}/render", post(render_route))
}

async fn reader(deps: &Deps, p: &ever_one_core::Principal) -> ApiResult<Access> {
    Ok(Access::require_anywhere(&deps.pool, &deps.tenancy, p, "observe:read").await?)
}

async fn writer(deps: &Deps, p: &ever_one_core::Principal) -> ApiResult<Access> {
    Ok(Access::require(&deps.pool, &deps.tenancy, p, "observe:write").await?)
}

fn store(deps: &Deps) -> ApiResult<std::sync::Arc<dyn ever_one_metrics_api::MetricsStore>> {
    deps.stores
        .get()
        .ok_or_else(|| ApiError::conflict("no metrics store is installed"))
}

/// A metrics query's body: a [`MetricQuery`] without its workspace, its range the last hour
/// unless given.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueryBody {
    series: String,
    #[serde(default)]
    agg: Agg,
    #[serde(default)]
    matchers: Vec<Matcher>,
    #[serde(default)]
    group_by: Vec<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    from: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    to: Option<OffsetDateTime>,
    #[serde(default)]
    step: Option<u32>,
}

async fn query(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<QueryBody>,
) -> ApiResult<Json<QueryResult>> {
    let access = reader(&deps, &p).await?;
    Ok(Json(query_in(&deps, access.workspace, body).await?))
}

/// A metrics query of `workspace` (the REST route's and the action's).
///
/// # Errors
/// A bad query; the store's failures.
pub(crate) async fn query_in(
    deps: &Deps,
    workspace: ever_one_core::WorkspaceId,
    body: QueryBody,
) -> Result<QueryResult, ever_one_core::OneError> {
    let ask = RenderAsk {
        vars: BTreeMap::new(),
        from: body.from,
        to: body.to,
        step: body.step,
    };
    let panel = PanelQuery {
        series: body.series,
        agg: body.agg,
        matchers: body.matchers,
        group_by: body.group_by,
    };
    let query = panel
        .at(workspace, ask.range(), ask.step, &BTreeMap::new())
        .map_err(ever_one_core::OneError::invalid)?;
    query.validate()?;
    let store = deps
        .stores
        .get()
        .ok_or_else(|| ever_one_core::OneError::conflict("no metrics store is installed"))?;
    store.query(&query).await
}

/// A custom dashboard's row, as the API shows it.
fn view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let at = |c: &str| -> Result<Option<String>, sqlx::Error> {
        Ok(r.try_get::<OffsetDateTime, _>(c)?.format(&Rfc3339).ok())
    };
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "project": r.try_get::<Option<String>, _>("project_id")?,
        "name": r.try_get::<String, _>("name")?,
        "vars": r.try_get::<Value, _>("vars")?,
        "panels": r.try_get::<Value, _>("panels")?,
        "builtin": false,
        "created_at": at("created_at")?,
        "updated_at": at("updated_at")?,
    }))
}

#[derive(Debug, Default, Deserialize)]
struct ListAsk {
    project: Option<String>,
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(ask): Query<ListAsk>,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    let rows = sqlx::query(
        "SELECT * FROM p_observe.dashboards
          WHERE workspace_id = $1 AND ($2::text IS NULL OR project_id IS NULL OR project_id = $2)
          ORDER BY project_id NULLS FIRST, name",
    )
    .bind(access.workspace.to_string())
    .bind(ask.project.as_deref())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::api)?;
    let items = rows
        .iter()
        .map(view)
        .collect::<Result<Vec<_>, _>>()
        .map_err(crate::api)?;
    let builtin: Vec<Value> = builtin()
        .into_iter()
        .map(|(id, d)| json!({ "id": id, "name": d.name, "vars": d.vars, "builtin": true }))
        .collect();
    Ok(Json(json!({ "builtin": builtin, "items": items })))
}

/// The dashboard `id` of the workspace: a built-in's definition, or a custom one's row.
async fn find(deps: &Deps, workspace: WorkspaceId, id: &str) -> ApiResult<(Definition, Value)> {
    if let Some((_, d)) = builtin().into_iter().find(|(b, _)| *b == id) {
        let shown = json!({ "id": id, "name": d.name, "vars": d.vars, "panels": d.panels, "builtin": true });
        return Ok((d, shown));
    }
    let row = sqlx::query("SELECT * FROM p_observe.dashboards WHERE id = $1 AND workspace_id = $2")
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(crate::api)?
        .ok_or_else(|| ApiError::not_found("dashboard"))?;
    let shown = view(&row).map_err(crate::api)?;
    let definition = Definition {
        name: shown["name"].as_str().unwrap_or_default().to_owned(),
        vars: serde_json::from_value(shown["vars"].clone()).unwrap_or_default(),
        panels: serde_json::from_value(shown["panels"].clone())
            .map_err(|_| ApiError::internal())?,
    };
    Ok((definition, shown))
}

async fn read(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    Ok(Json(find(&deps, access.workspace, &id).await?.1))
}

async fn export(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Definition>> {
    let access = reader(&deps, &p).await?;
    Ok(Json(find(&deps, access.workspace, &id).await?.0))
}

async fn render_route(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(ask): Json<RenderAsk>,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    let (definition, _) = find(&deps, access.workspace, &id).await?;
    let (from, to) = ask.range();
    let panels = render(store(&deps)?.as_ref(), access.workspace, &definition, &ask)
        .await
        .map_err(ApiError::invalid)?;
    Ok(Json(json!({
        "id": id,
        "name": definition.name,
        "from": from.format(&Rfc3339).ok(),
        "to": to.format(&Rfc3339).ok(),
        "panels": panels,
    })))
}

/// A dashboard written: a [`Definition`] and, for a project's, the project.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    name: String,
    #[serde(default)]
    vars: Vec<String>,
    panels: Vec<Panel>,
    #[serde(default)]
    project: Option<String>,
}

impl Written {
    fn definition(&self) -> Definition {
        Definition {
            name: self.name.trim().to_owned(),
            vars: self.vars.clone(),
            panels: self.panels.clone(),
        }
    }
}

/// The checked definition and project (one of the workspace's) of `body`.
async fn checked(deps: &Deps, workspace: WorkspaceId, body: &Written) -> ApiResult<()> {
    body.definition().check().map_err(ApiError::invalid)?;
    if let Some(project) = &body.project {
        let found = deps
            .projects
            .by_id(project)
            .await
            .map_err(|_| ApiError::invalid(format!("no project {project:?}")))?;
        if found.workspace != workspace {
            return Err(ApiError::invalid(format!("no project {project:?}")));
        }
    }
    Ok(())
}

fn json_of<T: Serialize>(value: &T) -> ApiResult<Value> {
    serde_json::to_value(value).map_err(|_| ApiError::internal())
}

async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Written>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let access = writer(&deps, &p).await?;
    checked(&deps, access.workspace, &body).await?;
    let id = format!("dsh_{}", ulid::Ulid::new().to_string().to_lowercase());
    let row = sqlx::query(
        "INSERT INTO p_observe.dashboards (id, workspace_id, project_id, name, vars, panels, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT DO NOTHING
         RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(body.project.as_deref())
    .bind(body.name.trim())
    .bind(json_of(&body.vars)?)
    .bind(json_of(&body.panels)?)
    .bind(access.account.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(crate::api)?
    .ok_or_else(|| ApiError::conflict("a dashboard of that name exists here"))?;
    Ok((StatusCode::CREATED, Json(view(&row).map_err(crate::api)?)))
}

async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Written>,
) -> ApiResult<Json<Value>> {
    let access = writer(&deps, &p).await?;
    checked(&deps, access.workspace, &body).await?;
    let row = sqlx::query(
        "UPDATE p_observe.dashboards
            SET project_id = $3, name = $4, vars = $5, panels = $6, updated_at = now()
          WHERE id = $1 AND workspace_id = $2
         RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(body.project.as_deref())
    .bind(body.name.trim())
    .bind(json_of(&body.vars)?)
    .bind(json_of(&body.panels)?)
    .fetch_optional(&deps.pool)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict("a dashboard of that name exists here")
        }
        _ => crate::api(e),
    })?
    .ok_or_else(|| ApiError::not_found("dashboard"))?;
    Ok(Json(view(&row).map_err(crate::api)?))
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = writer(&deps, &p).await?;
    let gone = sqlx::query("DELETE FROM p_observe.dashboards WHERE id = $1 AND workspace_id = $2")
        .bind(&id)
        .bind(access.workspace.to_string())
        .execute(&deps.pool)
        .await
        .map_err(crate::api)?
        .rows_affected();
    if gone == 0 {
        return Err(ApiError::not_found("dashboard"));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests;
