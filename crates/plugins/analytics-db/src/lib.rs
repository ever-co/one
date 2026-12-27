//! `analytics-db` — first-party, pseudonymous product analytics in Postgres (spec 005 §2.4; R91).
//!
//! - **Server events** come from the outbox: a curated list of product moments (a project
//!   created, a deployment, a member joining, a plan change, a console session) with ids and
//!   scalar facts only.
//! - **Client events** arrive at `POST /v1/analytics/events` from the shell, only after the person
//!   consented (the banner lives in the shell): at most 20 per call, only the events and keys in
//!   [`CLIENT_EVENTS`] (anything else is dropped), each value a short route-pattern-like string.
//!   An account may call the beacon [`BEACON_BURST`] times in a burst, refilled at
//!   [`BEACON_PER_MINUTE`] a minute, and store at most [`DAILY_CLIENT_EVENTS`] events a day;
//!   beyond either the beacon answers 429.
//! - Staff with `admin:read` see daily counts per event at `GET /v1/analytics/summary`.
//!
//! Every event also goes to any other registered sink (PostHog, Umami) through the `analytics`
//! registry; this plugin is one of those sinks.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_analytics_api::{
    Analytics, AnalyticsEvent, AnalyticsSink, clean_properties, valid_name,
};
use ever_one_core::{AccountId, Event, OneError, WorkspaceId};
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, SignedIn};
use ever_one_plugin_api::{
    Capability, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet, Plugin,
    PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_staff_api::Staff;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("analytics"),
    name: "Product analytics",
    version: "0.1.0",
    description: "Pseudonymous product events in Postgres, from the outbox and a consented beacon.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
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
        version: 20_261_024_300_000,
        name: "analytics",
        sql: include_str!("../migrations/20261024300000_analytics.sql"),
    },
    Migration {
        version: 20_261_025_100_000,
        name: "account_index",
        sql: include_str!("../migrations/20261025100000_account_index.sql"),
    },
];

const PRUNE_JOB: &str = "analytics.prune";
/// Events are kept this long.
const RETENTION_DAYS: i32 = 400;

/// Product moments taken from the outbox, and the scalar fields each keeps.
const TRACKED: [(&str, &[&str]); 9] = [
    ("project.created", &[]),
    ("project.deleted", &[]),
    ("deployment.created", &["env"]),
    ("deployment.promoted", &["env"]),
    ("member.joined", &["role"]),
    ("team.created", &[]),
    ("billing.updated", &["plan", "status", "standing"]),
    ("console.session_ended", &["seconds", "reason"]),
    ("task.finished", &["purpose", "ok", "seconds"]),
];

/// The events the shell may send, and the keys each keeps (an allowlist: anything else is
/// dropped before storage, so a new client field is a reviewed server change).
pub const CLIENT_EVENTS: [(&str, &[&str]); 1] = [("page.viewed", &["path"])];
/// Beacon calls an account may make at once.
pub const BEACON_BURST: f64 = 10.0;
/// Beacon calls an account regains per minute.
pub const BEACON_PER_MINUTE: f64 = 20.0;
/// Client events stored per account per day.
pub const DAILY_CLIENT_EVENTS: i64 = 5_000;
/// Accounts tracked by the in-memory limiter before idle ones are forgotten.
const LIMITER_ACCOUNTS: usize = 50_000;

/// A per-account token bucket for the beacon.
#[derive(Clone, Default)]
struct Limiter(Arc<Mutex<HashMap<AccountId, (f64, Instant)>>>);

impl Limiter {
    fn admit(&self, account: AccountId, now: Instant) -> bool {
        let mut buckets = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if buckets.len() >= LIMITER_ACCOUNTS {
            // A bucket idle this long has refilled; forgetting it changes nothing.
            let full = Duration::from_secs_f64(BEACON_BURST / BEACON_PER_MINUTE * 60.0);
            buckets.retain(|_, (_, at)| now.saturating_duration_since(*at) < full);
        }
        let (tokens, at) = buckets.entry(account).or_insert((BEACON_BURST, now));
        let refill = now.saturating_duration_since(*at).as_secs_f64() * BEACON_PER_MINUTE / 60.0;
        *tokens = (*tokens + refill).min(BEACON_BURST);
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// A client property value worth keeping: a short route-pattern-like string (`/projects/:id`),
/// never free text.
fn pattern_like(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'/' | b':' | b'_' | b'-' | b'.' | b'*' | b'?' | b'(' | b')'
                    )
            })
    })
}

/// The allowed keys of an allowed client event, or `None` for an event the shell may not send.
fn client_properties(name: &str, properties: &Map<String, Value>) -> Option<Map<String, Value>> {
    let (_, keys) = CLIENT_EVENTS.iter().find(|(n, _)| *n == name)?;
    Some(
        properties
            .iter()
            .filter(|(k, v)| keys.contains(&k.as_str()) && pattern_like(v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    analytics: Analytics,
    staff: Staff,
    limiter: Limiter,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

struct Db(PgPool);

#[async_trait]
impl AnalyticsSink for Db {
    fn id(&self) -> &'static str {
        "db"
    }

    async fn capture(&self, events: &[AnalyticsEvent]) -> Result<(), OneError> {
        for e in events {
            sqlx::query(
                "INSERT INTO p_analytics.events (id, name, account_id, workspace_id, properties, at)
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (id) DO NOTHING",
            )
            .bind(&e.id)
            .bind(&e.name)
            .bind(e.account.map(|a| a.to_string()))
            .bind(e.workspace.map(|w| w.to_string()))
            .bind(Value::Object(e.properties.clone()))
            .bind(e.at)
            .execute(&self.0)
            .await
            .map_err(pg)?;
        }
        Ok(())
    }
}

/// Outbox → product events.
struct Product(Deps);

#[async_trait]
impl EventConsumer for Product {
    fn name(&self) -> &'static str {
        "analytics.product"
    }

    fn wants(&self, event_type: &str) -> bool {
        TRACKED.iter().any(|(t, _)| *t == event_type)
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some((_, fields)) = TRACKED
            .iter()
            .find(|(t, _)| *t == event.event_type.as_str())
        else {
            return Ok(());
        };
        let workspace = event
            .topic
            .split(':')
            .nth(1)
            .and_then(|w| w.parse::<WorkspaceId>().ok());
        let mut kept = Map::new();
        for f in *fields {
            if let Some(v) = event.data.get(*f) {
                kept.insert((*f).to_owned(), v.clone());
            }
        }
        self.0
            .analytics
            .capture(&[AnalyticsEvent {
                id: format!("outbox:{}", event.id),
                name: event.event_type.clone(),
                account: None,
                workspace,
                properties: clean_properties(&kept),
                at: event.ts,
            }])
            .await;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientEvent {
    /// The client's own id for the event (dedupe; a ULID).
    id: String,
    name: String,
    #[serde(default)]
    properties: Map<String, Value>,
}

/// The consented beacon from the shell.
async fn beacon(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(events): Json<Vec<ClientEvent>>,
) -> ApiResult<StatusCode> {
    if events.len() > 20 {
        return Err(ApiError::invalid("at most 20 events per call"));
    }
    if !deps.limiter.admit(signed_in.account, Instant::now()) {
        return Err(OneError::too_many("analytics events; try again in a minute").into());
    }
    let today: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_analytics.events
          WHERE account_id = $1 AND at > now() - interval '1 day'",
    )
    .bind(signed_in.account.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    let room = DAILY_CLIENT_EVENTS.saturating_sub(today);
    if room <= 0 {
        return Err(OneError::too_many("analytics events today").into());
    }
    let workspace = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal)
        .await
        .ok();
    let now = OffsetDateTime::now_utc();
    let accepted: Vec<AnalyticsEvent> = events
        .into_iter()
        .filter(|e| valid_name(&e.name) && !e.id.is_empty() && e.id.len() <= 40)
        .filter_map(|e| {
            let kept = client_properties(&e.name, &e.properties)?;
            Some(AnalyticsEvent {
                id: format!("client:{}:{}", signed_in.account, e.id),
                name: e.name,
                account: Some(signed_in.account),
                workspace,
                // The contract's identity scrub stays as a second line behind the allowlist.
                properties: clean_properties(&kept),
                at: now,
            })
        })
        .take(usize::try_from(room).unwrap_or(0))
        .collect();
    deps.analytics.capture(&accepted).await;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Deserialize)]
struct SummaryQuery {
    days: Option<i32>,
}

/// Daily counts per event (staff).
async fn summary(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(q): Query<SummaryQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    deps.staff
        .require(&signed_in.principal, "admin:read")
        .await?;
    let rows = sqlx::query(
        "SELECT date_trunc('day', at) AS day, name, count(*) AS n,
                count(DISTINCT account_id) AS accounts, count(DISTINCT workspace_id) AS workspaces
           FROM p_analytics.events
          WHERE at > now() - make_interval(days => $1)
          GROUP BY 1, 2 ORDER BY 1 DESC, 3 DESC",
    )
    .bind(q.days.unwrap_or(30).clamp(1, 365))
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    Ok(Json(
        rows.iter()
            .map(|r| {
                let day: OffsetDateTime = r.try_get("day").unwrap_or(OffsetDateTime::UNIX_EPOCH);
                json!({
                    "day": day.date().to_string(),
                    "name": r.try_get::<String, _>("name").unwrap_or_default(),
                    "count": r.try_get::<i64, _>("n").unwrap_or(0),
                    "accounts": r.try_get::<i64, _>("accounts").unwrap_or(0),
                    "workspaces": r.try_get::<i64, _>("workspaces").unwrap_or(0),
                })
            })
            .collect(),
    ))
}

struct Prune(PgPool);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match sqlx::query(
            "DELETE FROM p_analytics.events WHERE at < now() - make_interval(days => $1)",
        )
        .bind(RETENTION_DAYS)
        .execute(&self.0)
        .await
        {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(pg(e)),
        }
    }
}

/// The plugin.
#[derive(Default)]
pub struct AnalyticsDbPlugin {
    deps: OnceLock<Deps>,
}

impl AnalyticsDbPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AnalyticsDbPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_analytics",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let pool = r.require::<PgPool>(MANIFEST.id)?;
        let analytics = r.require::<Analytics>(MANIFEST.id)?;
        analytics.register(Arc::new(Db(pool.clone())));
        let _ = self.deps.set(Deps {
            pool,
            analytics,
            staff: r.get::<Staff>().unwrap_or_default(),
            limiter: Limiter::default(),
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Product(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Prune(d.pool.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: PRUNE_JOB,
            every: Duration::from_hours(24),
            payload: json!({}),
        }]
    }
}

impl HttpSurface for AnalyticsDbPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/events", post(beacon))
            .route("/summary", get(summary))
            .with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;

    #[test]
    fn the_beacon_is_limited_per_account() {
        let limiter = super::Limiter::default();
        let (a, b) = (
            ever_one_core::AccountId::new(),
            ever_one_core::AccountId::new(),
        );
        let now = Instant::now();
        let burst = (0..50).filter(|_| limiter.admit(a, now)).count();
        assert_eq!(burst, 10);
        assert!(limiter.admit(b, now), "another account has its own bucket");
        assert!(!limiter.admit(a, now + Duration::from_secs(1)));
        assert!(
            limiter.admit(a, now + Duration::from_secs(3)),
            "one call every 3 s"
        );
    }

    #[test]
    fn client_events_keep_only_allowed_keys_and_pattern_values() {
        let props = json!({ "path": "/projects/:projectId", "email": "ada@example.com",
                            "referrer": "/x" });
        let kept = super::client_properties("page.viewed", props.as_object().unwrap()).unwrap();
        assert_eq!(
            serde_json::Value::Object(kept),
            json!({ "path": "/projects/:projectId" })
        );
        let free_text = json!({ "path": "/search?q=ada lovelace" });
        let kept = super::client_properties("page.viewed", free_text.as_object().unwrap()).unwrap();
        assert!(kept.is_empty(), "free text is not a pattern");
        assert!(super::client_properties("signup.clicked", &serde_json::Map::new()).is_none());
    }
}
