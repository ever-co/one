//! `webhooks` — outgoing webhooks per team, first-party (spec 001 D6 and US7): endpoints subscribe
//! to event types, every delivery is signed per Standard Webhooks (verifiable with any stock
//! library), retried on a schedule, and logged.
//!
//! - **Events** come from the outbox (a durable consumer). Only a catalogue of team events is
//!   offered, each with its own public fields — never a value, a token or a log body.
//! - **Signing**: `webhook-id` (the message), `webhook-timestamp`, `webhook-signature`
//!   (`v1,<base64 HMAC-SHA256>`), with a per-endpoint `whsec_` secret shown once and stored
//!   sealed (`ONE_SEAL_KEYS`).
//! - **Retries**: immediately, then 5 s, 5 min, 30 min, 2 h, 5 h, 10 h, 10 h; a 2xx is success.
//!   An endpoint failing for 5 days in a row is disabled (and says why).
//! - **Safety**: endpoints are `https` (plain `http` only for loopback installations) and must not
//!   resolve to private, loopback or link-local addresses (no SSRF into the platform's network;
//!   `allow_private` and a loopback installation admit private and loopback ones, never a
//!   link-local or cloud metadata address, and the delivery is pinned to the checked addresses
//!   either way). An endpoint is checked when it is created, and again before each delivery;
//!   redirects are not followed; responses are read up to 2 KiB for the log.
//! - **A sender plugin** (`webhooks-svix`) can take delivery over through the `WebhookSenders`
//!   slot: every catalogued event is then handed to it, and teams manage endpoints in its portal
//!   (`GET /v1/webhooks/portal`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod notify;
pub mod sign;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{Event, OneError, PendingEvent, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, PublicUrl, TopicAccess, TopicRule,
};
use ever_one_plugin_api::{
    Capability, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration,
    Schedule,
};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("webhooks"),
    name: "Webhooks",
    version: "0.1.0",
    description: "Outgoing webhooks per team: Standard Webhooks signing, retries, delivery log.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::HttpOutbound,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::SecretsRead,
    ],
    permissions: &["webhooks:read", "webhooks:manage"],
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_022_100_000,
    name: "webhooks",
    sql: include_str!("../migrations/20261022100000_webhooks.sql"),
}];

const DELIVER_JOB: &str = "webhooks.deliver";
/// Seconds to wait before attempt *n* (index 0 = the first try).
const SCHEDULE: [i64; 8] = [0, 5, 300, 1800, 7200, 18_000, 36_000, 36_000];
/// How long an endpoint may fail before it is disabled.
const DISABLE_AFTER: time::Duration = time::Duration::days(5);
/// Endpoints per team.
const MAX_ENDPOINTS: i64 = 20;

/// The events teams can subscribe to, and the fields each one carries.
pub const CATALOGUE: &[(&str, &str, &[&str])] = &[
    (
        "project.created",
        "A project was created or imported.",
        &["id", "slug"],
    ),
    (
        "project.updated",
        "A project's settings or pointer changed.",
        &["id", "slug"],
    ),
    (
        "project.deleted",
        "A project was deleted from the platform.",
        &["id", "slug"],
    ),
    (
        "project.rerendered",
        "A data-repo change was applied to the site.",
        &[
            "project_id",
            "slug",
            "sha",
            "action",
            "outcome",
            "deployment_id",
        ],
    ),
    (
        "deployment.created",
        "A deployment started.",
        &["id", "project_id", "env"],
    ),
    (
        "deployment.updated",
        "A deployment's status changed.",
        &["id", "project_id", "env", "status"],
    ),
    (
        "deployment.promoted",
        "A deployment was promoted to production.",
        &["id", "project_id", "env"],
    ),
    (
        "deployment.rolled_back",
        "An environment was rolled back.",
        &["id", "project_id", "env"],
    ),
    ("domain.verified", "A domain was verified.", &["name"]),
    (
        "domain.failed",
        "A domain failed verification.",
        &["name", "previous"],
    ),
    (
        "domain.attached",
        "A domain was attached to a project.",
        &["name", "project_id", "project"],
    ),
    (
        "domain.detached",
        "A domain was detached from a project.",
        &["name", "project_id", "project"],
    ),
    (
        "certificate.expiring",
        "An uploaded certificate ends in 30, 14 or 7 days, or has ended (days 0).",
        &["host", "days", "days_left"],
    ),
    (
        "secret.set",
        "A secret was set (its name only).",
        &["name", "environment", "project"],
    ),
    (
        "secret.deleted",
        "A secret was deleted (its name only).",
        &["name", "environment", "project"],
    ),
    (
        "member.joined",
        "Someone joined the team.",
        &["account_id", "role"],
    ),
    (
        "member.role_changed",
        "A member's role changed.",
        &["account_id", "role"],
    ),
    (
        "member.removed",
        "A member left or was removed.",
        &["account_id"],
    ),
    (
        "webhook.test",
        "A test message sent from the dashboard.",
        &["message"],
    ),
];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Allow endpoints on private addresses (self-hosting on a LAN; tests).
    allow_private: bool,
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    sealer: Arc<Sealer>,
    loopback: bool,
    settings: Arc<Settings>,
    senders: ever_one_webhooks_api::WebhookSenders,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn api(e: sqlx::Error) -> ApiError {
    ApiError::from(pg(e))
}

fn fields_of(event_type: &str) -> Option<&'static [&'static str]> {
    CATALOGUE
        .iter()
        .find(|(t, _, _)| *t == event_type)
        .map(|(_, _, f)| *f)
}

/// The catalogue's projection of an event's data (top-level fields only).
fn project(event_type: &str, data: &Value) -> Option<Value> {
    let fields = fields_of(event_type)?;
    let mut out = Map::new();
    for f in fields {
        if let Some(v) = data.get(*f) {
            out.insert((*f).to_owned(), v.clone());
        }
    }
    Some(Value::Object(out))
}

/// The workspace a topic belongs to (`<prefix>:<workspace>[:…]`).
fn workspace_of(topic: &str) -> Option<WorkspaceId> {
    topic.split(':').nth(1)?.parse().ok()
}

/// Checks an endpoint URL's shape (not its resolution).
fn check_url(raw: &str, loopback: bool) -> Result<url::Url, OneError> {
    let url = url::Url::parse(raw).map_err(|_| OneError::invalid("that is not a URL"))?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if loopback && local => {}
        _ => return Err(OneError::invalid("webhook endpoints are https URLs")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(OneError::invalid(
            "credentials do not belong in the URL; use the signing secret",
        ));
    }
    if url.host_str().is_none() || raw.len() > 2048 {
        return Err(OneError::invalid("that is not a usable endpoint URL"));
    }
    Ok(url)
}

/// Refuses endpoints that resolve to private addresses (unless `open`: private ones allowed), and
/// to link-local or cloud metadata ones even then, and returns the addresses
/// it checked: the delivery then connects only to those ([`pinned`]), so a second lookup cannot
/// be rebound (security walkthrough T5), whether or not private targets are allowed.
async fn check_resolution(
    open: bool,
    url: &url::Url,
) -> Result<(String, Vec<std::net::SocketAddr>), String> {
    let (name, addrs) = resolve(url).await?;
    refuse_barred(open, &addrs)?;
    if addrs.is_empty() {
        return Err("the endpoint does not resolve".into());
    }
    Ok((name, addrs))
}

/// The addresses an endpoint's host stands for: a literal as written, with no lookup (and `[v6]`
/// is not a name a resolver knows), or what a name answers within 5 s.
async fn resolve(url: &url::Url) -> Result<(String, Vec<std::net::SocketAddr>), String> {
    let port = url.port_or_known_default().unwrap_or(443);
    Ok(match url.host() {
        Some(url::Host::Ipv4(ip)) => (ip.to_string(), vec![(ip, port).into()]),
        Some(url::Host::Ipv6(ip)) => (ip.to_string(), vec![(ip, port).into()]),
        Some(url::Host::Domain(domain)) => (
            domain.to_owned(),
            tokio::time::timeout(Duration::from_secs(5), lookup(domain, port))
                .await
                .map_err(|_| "DNS: no answer within 5 s".to_owned())?
                .map_err(|e| format!("DNS: {e}"))?,
        ),
        None => return Err("the endpoint has no host".into()),
    })
}

/// Refuses any of `addrs` that `public::is_barred` bars: private ones unless `open`, link-local
/// and cloud metadata ones always.
fn refuse_barred(open: bool, addrs: &[std::net::SocketAddr]) -> Result<(), String> {
    if addrs
        .iter()
        .any(|a| ever_one_outbound::public::is_barred(a.ip(), open))
    {
        return Err(if open {
            "the endpoint resolves to a link-local or cloud metadata address".into()
        } else {
            "the endpoint resolves to a private address".into()
        });
    }
    Ok(())
}

/// Checks an endpoint when a team creates it: its shape ([`check_url`]),
/// and the addresses it stands for now. A literal, or a name answering an address a delivery may
/// not reach, is refused at once, instead of failing every delivery until the endpoint is
/// disabled. A name that does not resolve yet is kept; each delivery checks it again.
async fn check_endpoint(raw: &str, loopback: bool, open: bool) -> Result<url::Url, OneError> {
    let url = check_url(raw, loopback)?;
    if let Ok((_, addrs)) = resolve(&url).await {
        refuse_barred(open, &addrs).map_err(OneError::invalid)?;
    }
    Ok(url)
}

/// The client a delivery and a notification post through, after [`check_resolution`]: it
/// connects only to `addrs`, the addresses that were checked, and never asks a resolver for
/// `name` again, so a second lookup cannot rebind it to another address (security walkthrough
/// T5). TLS still verifies the host name. No proxy (a proxy would resolve the
/// name again, around the pin) and no redirects.
fn pinned(
    name: &str,
    addrs: &[std::net::SocketAddr],
    timeout: Duration,
) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(name, addrs)
        .build()
}

/// The addresses `domain:port` answers, from the system's resolver. This crate's tests answer the
/// names they choose themselves (`tests::answer`), to show what a delivery does with a name that
/// answers a metadata address.
async fn lookup(domain: &str, port: u16) -> std::io::Result<Vec<std::net::SocketAddr>> {
    #[cfg(test)]
    if let Some(addrs) = tests::answer(domain, port) {
        return Ok(addrs);
    }
    Ok(tokio::net::lookup_host((domain, port)).await?.collect())
}

// ── fan-out: outbox events → messages + deliveries ──────────────────────────

struct Fanout(Deps);

#[async_trait]
impl EventConsumer for Fanout {
    fn name(&self) -> &'static str {
        "webhooks.fanout"
    }

    fn wants(&self, event_type: &str) -> bool {
        fields_of(event_type).is_some()
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(workspace) = workspace_of(&event.topic) else {
            return Ok(());
        };
        let Some(data) = project(&event.event_type, &event.data) else {
            return Ok(());
        };
        // A sender plugin delivers instead (retried by this consumer until it accepts).
        if let Some(sender) = self.0.senders.get() {
            let payload = json!({ "type": event.event_type.as_str(),
                "timestamp": event.ts.format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default(),
                "data": data });
            return sender
                .send(&ever_one_webhooks_api::OutgoingMessage {
                    id: format!("msg_{}", event.id.to_string().to_lowercase()),
                    workspace,
                    event_type: event.event_type.clone(),
                    payload,
                })
                .await;
        }
        enqueue(
            &self.0,
            workspace,
            &event.event_type,
            &data,
            &event.id.to_string(),
            None,
        )
        .await?;
        // Send now (real time); the schedule only picks up retries and anything missed.
        let deps = self.0.clone();
        tokio::spawn(async move {
            if let Err(e) = deliver_due(&deps).await {
                tracing::warn!(error = %e, "webhooks: immediate delivery pass failed");
            }
        });
        Ok(())
    }
}

/// Records one message and a pending delivery per subscribed endpoint (or just `only`).
async fn enqueue(
    deps: &Deps,
    workspace: WorkspaceId,
    event_type: &str,
    data: &Value,
    source_id: &str,
    only: Option<&str>,
) -> Result<(), OneError> {
    let endpoints: Vec<String> = sqlx::query(
        "SELECT id FROM p_webhooks.endpoints
          WHERE workspace_id = $1 AND enabled
            AND ($2::text IS NULL OR id = $2)
            AND (cardinality(event_types) = 0 OR $3 = ANY(event_types) OR $2::text IS NOT NULL)",
    )
    .bind(workspace.to_string())
    .bind(only)
    .bind(event_type)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?
    .iter()
    .filter_map(|r| r.try_get("id").ok())
    .collect();
    if endpoints.is_empty() {
        return Ok(());
    }
    let message = format!("msg_{}", ulid::Ulid::new().to_string().to_lowercase());
    let payload = json!({ "type": event_type, "timestamp": OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339).unwrap_or_default(), "data": data });
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // The source event id makes a replayed consumer pass idempotent.
    let inserted = sqlx::query(
        "INSERT INTO p_webhooks.messages (id, workspace_id, source_id, event_type, payload)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (source_id) DO NOTHING",
    )
    .bind(&message)
    .bind(workspace.to_string())
    .bind(source_id)
    .bind(event_type)
    .bind(&payload)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if inserted == 0 {
        return Ok(());
    }
    for endpoint in endpoints {
        sqlx::query(
            "INSERT INTO p_webhooks.deliveries (id, endpoint_id, message_id, workspace_id, next_attempt_at)
             VALUES ($1, $2, $3, $4, now())",
        )
        .bind(format!("dlv_{}", ulid::Ulid::new().to_string().to_lowercase()))
        .bind(&endpoint)
        .bind(&message)
        .bind(workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

// ── delivery ────────────────────────────────────────────────────────────────

struct Deliver(Deps);

#[async_trait]
impl JobHandler for Deliver {
    fn kind(&self) -> &'static str {
        DELIVER_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match deliver_due(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// Sends every due delivery once, each in a transaction of its own (see [`deliver_one`]).
async fn deliver_due(deps: &Deps) -> Result<usize, OneError> {
    let mut sent = 0;
    for _ in 0..10 {
        let due: Vec<String> = sqlx::query_scalar(
            "SELECT d.id FROM p_webhooks.deliveries d
               JOIN p_webhooks.endpoints e ON e.id = d.endpoint_id
              WHERE d.status = 'pending' AND d.next_attempt_at <= now() AND e.enabled
              ORDER BY d.next_attempt_at
              LIMIT 25",
        )
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
        let mut progressed = false;
        for id in &due {
            if deliver_one(deps, id).await? {
                sent += 1;
                progressed = true;
            }
        }
        if !progressed {
            return Ok(sent);
        }
    }
    Ok(sent)
}

/// Sends one delivery if no other worker holds it and it is still due; `false` otherwise.
///
/// Its transaction first takes the delivery's advisory lock, so two workers never send it twice,
/// and a worker that ends mid-send frees it at once. The transaction writes nothing and locks no
/// row until the result is recorded after the send, so it has no transaction id while the
/// endpoint answers: durable consumers read no event past an open transaction that has one. The
/// send itself is bounded (a 5 s lookup, a 15 s request).
async fn deliver_one(deps: &Deps, id: &str) -> Result<bool, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let held: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('webhooks:delivery:' || $1, 0))",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if !held {
        return Ok(false);
    }
    let Some(r) = sqlx::query(
        "SELECT d.attempts, d.endpoint_id, d.message_id, e.url, e.secret_sealed, m.payload
           FROM p_webhooks.deliveries d
           JOIN p_webhooks.endpoints e ON e.id = d.endpoint_id
           JOIN p_webhooks.messages m ON m.id = d.message_id
          WHERE d.id = $1 AND d.status = 'pending' AND d.next_attempt_at <= now() AND e.enabled",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    else {
        // Ended here, not dropped: a dropped transaction rolls back (and frees the lock) only when
        // its connection is next used, and until then every other worker skips this delivery.
        tx.rollback().await.map_err(pg)?;
        return Ok(false);
    };
    let get = |c: &str| r.try_get::<String, _>(c).unwrap_or_default();
    let attempts: i32 = r.try_get("attempts").unwrap_or(0);
    let endpoint = get("endpoint_id");
    let message = get("message_id");
    let payload: Value = r.try_get("payload").unwrap_or(Value::Null);
    let outcome = send_one(
        deps,
        &endpoint,
        &get("url"),
        &get("secret_sealed"),
        &message,
        &payload,
    )
    .await;
    let attempt = attempts + 1;
    let (status, next): (&str, Option<i64>) = if outcome.ok {
        ("succeeded", None)
    } else {
        match SCHEDULE.get(usize::try_from(attempt).unwrap_or(usize::MAX)) {
            Some(wait) => ("pending", Some(*wait)),
            None => ("failed", None),
        }
    };
    sqlx::query(
        "UPDATE p_webhooks.deliveries
            SET status = $2, attempts = $3, last_status = $4, last_response = $5,
                last_error = $6, last_attempt_at = now(),
                next_attempt_at = CASE WHEN $7::bigint IS NULL THEN next_attempt_at
                                       ELSE now() + make_interval(secs => $7::bigint) END
          WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(attempt)
    .bind(outcome.status.map(i32::from))
    .bind(&outcome.body)
    .bind(&outcome.error)
    .bind(next)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query(
        "UPDATE p_webhooks.endpoints SET
            failing_since = CASE WHEN $2 THEN NULL ELSE COALESCE(failing_since, now()) END,
            enabled = CASE WHEN NOT $2 AND failing_since < now() - make_interval(days => $3::int)
                           THEN false ELSE enabled END,
            disabled_reason = CASE WHEN NOT $2 AND failing_since < now() - make_interval(days => $3::int)
                           THEN 'failing for 5 days' ELSE disabled_reason END
          WHERE id = $1",
    )
    .bind(&endpoint)
    .bind(outcome.ok)
    .bind(i32::try_from(DISABLE_AFTER.whole_days()).unwrap_or(5))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    Ok(true)
}

struct Outcome {
    ok: bool,
    status: Option<u16>,
    body: Option<String>,
    error: Option<String>,
}

async fn send_one(
    deps: &Deps,
    endpoint: &str,
    raw_url: &str,
    sealed: &str,
    message: &str,
    payload: &Value,
) -> Outcome {
    let fail = |error: String| Outcome {
        ok: false,
        status: None,
        body: None,
        error: Some(error),
    };
    let url = match check_url(raw_url, deps.loopback) {
        Ok(u) => u,
        Err(e) => return fail(e.to_string()),
    };
    let (name, addrs) =
        match check_resolution(deps.settings.allow_private || deps.loopback, &url).await {
            Ok(p) => p,
            Err(e) => return fail(e),
        };
    // Connect to the address that was checked, and to no other.
    let http = match pinned(&name, &addrs, Duration::from_secs(15)) {
        Ok(c) => c,
        Err(e) => return fail(format!("client: {e}")),
    };
    let Ok(secret) = deps
        .sealer
        .open_str(sealed, &format!("webhooks:{endpoint}"))
    else {
        return fail("the signing secret could not be opened".into());
    };
    let body = payload.to_string();
    let ts = OffsetDateTime::now_utc().unix_timestamp();
    let signature = match sign::signature(&secret, message, ts, &body) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let sent = http
        .post(url)
        .header("content-type", "application/json")
        .header("user-agent", "Ever-One-Webhooks/1")
        .header("webhook-id", message)
        .header("webhook-timestamp", ts.to_string())
        .header("webhook-signature", signature)
        .body(body)
        .send()
        .await;
    match sent {
        Ok(r) => {
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            let snippet: String = text.chars().take(2048).collect();
            Outcome {
                ok: (200..300).contains(&status),
                status: Some(status),
                body: Some(snippet),
                error: None,
            }
        }
        Err(e) => fail(if e.is_timeout() {
            "timed out".into()
        } else {
            "could not connect".into()
        }),
    }
}

// ── HTTP ────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
struct EndpointView {
    id: String,
    url: String,
    description: String,
    event_types: Vec<String>,
    enabled: bool,
    disabled_reason: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    failing_since: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

const ENDPOINT_COLUMNS: &str =
    "id, url, description, event_types, enabled, disabled_reason, failing_since, created_at";

fn endpoint_view(r: &sqlx::postgres::PgRow) -> Result<EndpointView, sqlx::Error> {
    Ok(EndpointView {
        id: r.try_get("id")?,
        url: r.try_get("url")?,
        description: r.try_get("description")?,
        event_types: r.try_get("event_types")?,
        enabled: r.try_get("enabled")?,
        disabled_reason: r.try_get("disabled_reason")?,
        failing_since: r.try_get("failing_since")?,
        created_at: r.try_get("created_at")?,
    })
}

async fn event_types(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:read").await?;
    Ok(Json(
        CATALOGUE
            .iter()
            .map(|(t, d, f)| json!({ "type": t, "description": d, "fields": f }))
            .collect(),
    ))
}

/// Who delivers: first-party, or a sender plugin with its endpoint portal (a short-lived link).
async fn portal(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:manage").await?;
    match deps.senders.get() {
        Some(sender) => Ok(Json(json!({
            "sender": sender.id(),
            "url": sender.portal_url(a.workspace).await?,
        }))),
        None => Ok(Json(json!({ "sender": "first-party", "url": null }))),
    }
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<EndpointView>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:read").await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ENDPOINT_COLUMNS} FROM p_webhooks.endpoints WHERE workspace_id = $1 ORDER BY created_at"
    )))
    .bind(a.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    rows.iter()
        .map(endpoint_view)
        .collect::<Result<Vec<_>, _>>()
        .map(Json)
        .map_err(api)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    url: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    event_types: Vec<String>,
}

fn check_types(types: &[String]) -> ApiResult<()> {
    for t in types {
        if fields_of(t).is_none() {
            return Err(ApiError::invalid(format!("unknown event type `{t}`")));
        }
    }
    Ok(())
}

async fn audit(
    deps: &Deps,
    a: &Access,
    action: &str,
    endpoint: &str,
    data: Value,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    audit_in(&mut tx, a, action, endpoint, data).await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// The audit row and the `webhooks.changed` event of a change, in the caller's transaction.
async fn audit_in(
    tx: &mut sqlx::PgConnection,
    a: &Access,
    action: &str,
    endpoint: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        &mut *tx,
        &ever_one_audit::Entry::new(&a.principal, action)
            .in_workspace(a.workspace)
            .target(format!("webhook:{endpoint}"))
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            format!("webhooks:{}", a.workspace),
            "webhooks.changed",
            json!({ "id": endpoint }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// The team's endpoints; `create` reads it twice.
async fn endpoint_count<'e>(db: impl sqlx::PgExecutor<'e>, workspace: &str) -> ApiResult<i64> {
    sqlx::query("SELECT count(*) AS n FROM p_webhooks.endpoints WHERE workspace_id = $1")
        .bind(workspace)
        .fetch_one(db)
        .await
        .map_err(api)?
        .try_get("n")
        .map_err(api)
}

fn at_the_limit() -> ApiError {
    ApiError::too_many(format!("a team can have {MAX_ENDPOINTS} webhook endpoints"))
}

async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Create>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:manage").await?;
    let workspace = a.workspace.to_string();
    // The limit first: a team at it is told so without a lookup of up to 5 s.
    if endpoint_count(&deps.pool, &workspace).await? >= MAX_ENDPOINTS {
        return Err(at_the_limit());
    }
    let open = deps.settings.allow_private || deps.loopback;
    let url = check_endpoint(&body.url, deps.loopback, open).await?;
    check_types(&body.event_types)?;
    let id = format!("ep_{}", ulid::Ulid::new().to_string().to_lowercase());
    let secret = sign::new_secret();
    let sealed = deps
        .sealer
        .seal_str(&secret, &format!("webhooks:{id}"))
        .map_err(|e| ApiError::from(OneError::internal(e)))?;
    // Counted again under a lock per team, in the insert's transaction: the check above may wait
    // up to 5 s, as long as the requester's name makes it, and creates sent in parallel would
    // all pass the first count.
    let mut tx = deps.pool.begin().await.map_err(api)?;
    // The e2e `creates_sent_in_parallel_never_pass_the_webhook_limit` takes this same key to hold
    // the team's lock: change it there too.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('p_webhooks.endpoints:' || $1))")
        .bind(&workspace)
        .execute(&mut *tx)
        .await
        .map_err(api)?;
    if endpoint_count(&mut *tx, &workspace).await? >= MAX_ENDPOINTS {
        return Err(at_the_limit());
    }
    sqlx::query(
        "INSERT INTO p_webhooks.endpoints (id, workspace_id, url, description, event_types, secret_sealed, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(url.as_str())
    .bind(body.description.chars().take(200).collect::<String>())
    .bind(&body.event_types)
    .bind(&sealed)
    .bind(a.account.to_string())
    .execute(&mut *tx)
    .await
    .map_err(api)?;
    audit_in(
        &mut tx,
        &a,
        "webhook.created",
        &id,
        json!({ "url": url.as_str() }),
    )
    .await?;
    tx.commit().await.map_err(api)?;
    // The secret is shown once, now; afterwards only rotation can reveal a new one.
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": id, "secret": secret })),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    enabled: Option<bool>,
    description: Option<String>,
    event_types: Option<Vec<String>>,
}

async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Update>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:manage").await?;
    if let Some(t) = &body.event_types {
        check_types(t)?;
    }
    let n = sqlx::query(
        "UPDATE p_webhooks.endpoints SET
            enabled = COALESCE($3, enabled),
            disabled_reason = CASE WHEN $3 IS TRUE THEN NULL ELSE disabled_reason END,
            failing_since = CASE WHEN $3 IS TRUE THEN NULL ELSE failing_since END,
            description = COALESCE($4, description),
            event_types = COALESCE($5, event_types), updated_at = now()
          WHERE id = $1 AND workspace_id = $2",
    )
    .bind(&id)
    .bind(a.workspace.to_string())
    .bind(body.enabled)
    .bind(body.description)
    .bind(body.event_types)
    .execute(&deps.pool)
    .await
    .map_err(api)?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("no such endpoint"));
    }
    audit(
        &deps,
        &a,
        "webhook.updated",
        &id,
        json!({ "enabled": body.enabled }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:manage").await?;
    let n = sqlx::query("DELETE FROM p_webhooks.endpoints WHERE id = $1 AND workspace_id = $2")
        .bind(&id)
        .bind(a.workspace.to_string())
        .execute(&deps.pool)
        .await
        .map_err(api)?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("no such endpoint"));
    }
    audit(&deps, &a, "webhook.deleted", &id, json!({})).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rotate(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:manage").await?;
    let secret = sign::new_secret();
    let sealed = deps
        .sealer
        .seal_str(&secret, &format!("webhooks:{id}"))
        .map_err(|e| ApiError::from(OneError::internal(e)))?;
    let n = sqlx::query(
        "UPDATE p_webhooks.endpoints SET secret_sealed = $3, updated_at = now()
          WHERE id = $1 AND workspace_id = $2",
    )
    .bind(&id)
    .bind(a.workspace.to_string())
    .bind(&sealed)
    .execute(&deps.pool)
    .await
    .map_err(api)?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("no such endpoint"));
    }
    audit(&deps, &a, "webhook.secret_rotated", &id, json!({})).await?;
    Ok(Json(json!({ "secret": secret })))
}

async fn test(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:manage").await?;
    let exists =
        sqlx::query("SELECT 1 FROM p_webhooks.endpoints WHERE id = $1 AND workspace_id = $2")
            .bind(&id)
            .bind(a.workspace.to_string())
            .fetch_optional(&deps.pool)
            .await
            .map_err(api)?
            .is_some();
    if !exists {
        return Err(ApiError::not_found("no such endpoint"));
    }
    enqueue(
        &deps,
        a.workspace,
        "webhook.test",
        &json!({ "message": "Hello from Ever One" }),
        &format!("test:{}", ulid::Ulid::new()),
        Some(&id),
    )
    .await?;
    deliver_due(&deps).await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Deserialize)]
struct Page {
    limit: Option<i64>,
}

async fn deliveries(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<Page>,
) -> ApiResult<Json<Vec<Value>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:read").await?;
    let rows = sqlx::query(
        "SELECT d.id, d.message_id, m.event_type, d.status, d.attempts, d.last_status,
                d.last_response, d.last_error, d.last_attempt_at, d.next_attempt_at, d.created_at
           FROM p_webhooks.deliveries d JOIN p_webhooks.messages m ON m.id = d.message_id
          WHERE d.endpoint_id = $1 AND d.workspace_id = $2
          ORDER BY d.created_at DESC LIMIT $3",
    )
    .bind(&id)
    .bind(a.workspace.to_string())
    .bind(q.limit.unwrap_or(50).clamp(1, 200))
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    let fmt = |t: Option<OffsetDateTime>| {
        t.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
    };
    Ok(Json(
        rows.iter()
            .map(|r| {
                json!({
                    "id": r.try_get::<String, _>("id").unwrap_or_default(),
                    "message_id": r.try_get::<String, _>("message_id").unwrap_or_default(),
                    "event_type": r.try_get::<String, _>("event_type").unwrap_or_default(),
                    "status": r.try_get::<String, _>("status").unwrap_or_default(),
                    "attempts": r.try_get::<i32, _>("attempts").unwrap_or(0),
                    "response_status": r.try_get::<Option<i32>, _>("last_status").unwrap_or(None),
                    "response": r.try_get::<Option<String>, _>("last_response").unwrap_or(None),
                    "error": r.try_get::<Option<String>, _>("last_error").unwrap_or(None),
                    "last_attempt_at": fmt(r.try_get("last_attempt_at").unwrap_or(None)),
                    "next_attempt_at": fmt(r.try_get("next_attempt_at").ok()),
                    "created_at": fmt(r.try_get("created_at").ok()),
                })
            })
            .collect(),
    ))
}

async fn retry(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(delivery): Path<String>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "webhooks:manage").await?;
    let n = sqlx::query(
        "UPDATE p_webhooks.deliveries SET status = 'pending', next_attempt_at = now()
          WHERE id = $1 AND workspace_id = $2 AND status <> 'pending'",
    )
    .bind(&delivery)
    .bind(a.workspace.to_string())
    .execute(&deps.pool)
    .await
    .map_err(api)?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("no such finished delivery"));
    }
    deliver_due(&deps).await?;
    Ok(StatusCode::ACCEPTED)
}

// ── wiring ──────────────────────────────────────────────────────────────────

/// The plugin.
#[derive(Default)]
pub struct WebhooksPlugin {
    deps: OnceLock<Deps>,
}

impl WebhooksPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for WebhooksPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[ever_one_plugin_api::SealedColumn {
            table: "p_webhooks.endpoints",
            column: "secret_sealed",
            key: &["id"],
            aad: "webhooks:{id}",
            seals_plain: false,
        }]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_webhooks",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let loopback = on_loopback(r.get::<PublicUrl>().as_ref());
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            loopback,
            settings: Arc::new(settings(cx.config())?),
            senders: r
                .get::<ever_one_webhooks_api::WebhookSenders>()
                .unwrap_or_default(),
        });
        // The `webhook` notification channel (spec 038 / H17), when notifications are composed.
        if let (Some(deps), Some(channels)) = (
            self.deps.get(),
            r.get::<ever_one_notify_api::NotifyChannels>(),
        ) {
            channels.register(Arc::new(notify::WebhookChannel {
                loopback: deps.loopback,
                open: deps.settings.allow_private || deps.loopback,
            }));
        }
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/settings/webhooks")?])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Fanout(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Deliver(d.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: DELIVER_JOB,
            every: Duration::from_secs(5),
            payload: json!({}),
        }]
    }
}

impl HttpSurface for WebhooksPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(list).post(create))
            .route("/event-types", get(event_types))
            .route("/portal", get(portal))
            .route("/{id}", axum::routing::patch(update).delete(remove))
            .route("/{id}/rotate", post(rotate))
            .route("/{id}/test", post(test))
            .route("/{id}/deliveries", get(deliveries))
            .route("/deliveries/{delivery}/retry", post(retry))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "webhooks:",
            access: TopicAccess::Workspace {
                permission: "webhooks:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[("webhooks.changed", &["id"])]
    }
}

/// Whether the installation answers on loopback, by its own rule of "this machine"
/// (`PublicUrl::is_loopback`): a user name in front of the host is not loopback, so
/// `http://localhost:80@evil.example.com` is not.
fn on_loopback(public_url: Option<&PublicUrl>) -> bool {
    public_url.is_some_and(PublicUrl::is_loopback)
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use serde_json::json;

    /// The resolver's fixed answers in these tests: names under `lookup.test`, which no real
    /// resolver answers, each with one address.
    pub(super) fn answer(domain: &str, port: u16) -> Option<Vec<SocketAddr>> {
        let ip = match domain {
            "metadata-v4.lookup.test" => "169.254.169.254",
            "metadata-v6.lookup.test" => "fd00:ec2::254",
            "metadata-alibaba.lookup.test" => "100.100.100.200",
            "loopback.lookup.test" => "127.0.0.1",
            "lan.lookup.test" => "10.0.0.5",
            _ => return None,
        };
        Some(vec![SocketAddr::new(ip.parse().ok()?, port)])
    }

    /// With private endpoints allowed (`allow_private`, or a loopback
    /// installation), a delivery still resolves and pins the endpoint, and refuses a link-local
    /// or cloud metadata address, as a literal or as a name's answer. Controls: a name answering
    /// loopback and a private literal are pinned to what was checked when allowed, and refused
    /// when not.
    #[tokio::test]
    async fn a_webhook_never_reaches_a_metadata_address_even_when_private_ones_are_allowed() {
        let url = |raw: &str| url::Url::parse(raw).unwrap();
        for raw in [
            "https://metadata-v4.lookup.test/hook",
            "https://metadata-v6.lookup.test/hook",
            "https://metadata-alibaba.lookup.test/hook",
            "https://169.254.169.254/hook",
            "https://[fd00:ec2::254]/hook",
            "http://[::ffff:169.254.169.254]/hook",
        ] {
            let refused = super::check_resolution(true, &url(raw)).await.unwrap_err();
            assert!(refused.contains("metadata address"), "{raw}: {refused}");
            let refused = super::check_resolution(false, &url(raw)).await.unwrap_err();
            assert!(refused.contains("private address"), "{raw}: {refused}");
        }
        let (name, addrs) =
            super::check_resolution(true, &url("https://loopback.lookup.test:8443/h"))
                .await
                .unwrap();
        assert_eq!(name, "loopback.lookup.test");
        assert_eq!(addrs, vec!["127.0.0.1:8443".parse::<SocketAddr>().unwrap()]);
        let (_, addrs) = super::check_resolution(true, &url("https://lan.lookup.test/h"))
            .await
            .unwrap();
        assert_eq!(addrs, vec!["10.0.0.5:443".parse::<SocketAddr>().unwrap()]);
        for raw in ["https://loopback.lookup.test/h", "https://10.0.0.5/h"] {
            let refused = super::check_resolution(false, &url(raw)).await.unwrap_err();
            assert!(refused.contains("private address"), "{raw}: {refused}");
        }
    }

    /// Deliveries and notifications post through `pinned`, which connects
    /// only to the addresses `check_resolution` checked. No real resolver answers
    /// `loopback.lookup.test` (this crate's test resolver answers it for the check), so only the
    /// pin can take the request to the listener. Control: the same request through a client
    /// without the pin does not get there.
    #[tokio::test]
    async fn a_pinned_client_reaches_only_the_address_that_was_checked() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::post(|| async { axum::http::StatusCode::NO_CONTENT }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let url = url::Url::parse(&format!("http://loopback.lookup.test:{port}/hook")).unwrap();
        let (name, addrs) = super::check_resolution(true, &url).await.unwrap();
        let timeout = std::time::Duration::from_secs(5);
        let answer = super::pinned(&name, &addrs, timeout)
            .unwrap()
            .post(url.clone())
            .send()
            .await;
        assert!(
            answer.as_ref().is_ok_and(|r| r.status().as_u16() == 204),
            "the pin takes the request to the listener: {answer:?}"
        );
        let unpinned = reqwest::Client::builder()
            .timeout(timeout)
            .no_proxy()
            .build()
            .unwrap();
        assert!(
            unpinned.post(url).send().await.is_err(),
            "only the pin answers the name"
        );
    }

    /// An endpoint is checked when it is created, not only for its shape. A
    /// literal, or a name answering an address no delivery may reach, is refused: a private one
    /// unless private endpoints are allowed, a link-local or cloud metadata one even then.
    /// Controls: allowed, a name answering a LAN address is kept; a name that does not resolve
    /// yet is kept (each delivery checks it again); the shape is still checked.
    #[tokio::test]
    async fn an_endpoint_no_delivery_may_reach_is_refused_when_it_is_created() {
        for (raw, open) in [
            ("https://metadata-v4.lookup.test/hook", true),
            ("https://169.254.169.254/hook", true),
            ("https://[fd00:ec2::254]/hook", true),
            ("https://lan.lookup.test/hook", false),
            ("https://10.0.0.5/hook", false),
        ] {
            let refused = super::check_endpoint(raw, false, open).await.unwrap_err();
            assert!(
                refused.to_string().contains("the endpoint resolves to"),
                "{raw}: {refused}"
            );
        }
        let kept = super::check_endpoint("https://lan.lookup.test/hook", false, true).await;
        assert!(kept.is_ok(), "{kept:?}");
        let later = super::check_endpoint("https://receiver.invalid/hook", false, false).await;
        assert!(later.is_ok(), "{later:?}");
        let shape = super::check_endpoint("http://lan.lookup.test/hook", false, true).await;
        assert!(shape.is_err(), "{shape:?}");
    }

    #[test]
    fn endpoints_must_be_public_https() {
        assert!(super::check_url("https://hooks.example.com/x", false).is_ok());
        assert!(super::check_url("http://hooks.example.com/x", false).is_err());
        assert!(super::check_url("http://localhost:9000/x", true).is_ok());
        assert!(super::check_url("https://u:p@hooks.example.com", false).is_err());
        for ip in [
            "10.0.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "192.168.1.5",
            "100.64.0.1",
            "::1",
            "fd00::1",
            // Spec 007's threat T5: the other refused ranges.
            "0.1.2.3",
            "198.18.0.1",
            "240.0.0.1",
            "224.0.0.1",
            "ff02::1",
            "64:ff9b::a00:1",
            "2002:a00:1::1",
        ] {
            assert!(
                ever_one_outbound::public::is_reserved(ip.parse::<IpAddr>().unwrap()),
                "{ip}"
            );
        }
        assert!(!ever_one_outbound::public::is_reserved(
            "8.8.8.8".parse().unwrap()
        ));
        assert!(!ever_one_outbound::public::is_reserved(
            "2606:4700::1111".parse().unwrap()
        ));
    }

    #[test]
    fn payloads_carry_only_catalogue_fields() {
        let data = json!({ "id": "p1", "slug": "acme", "token": "nope" });
        assert_eq!(
            super::project("project.created", &data),
            Some(json!({ "id": "p1", "slug": "acme" }))
        );
        assert_eq!(super::project("logs.appended", &data), None);
        assert!(super::workspace_of("projects:01J9ABCDEFGHJKMNPQRSTVWXYZ").is_some());
        assert!(super::workspace_of("user:x").is_none());
    }

    /// The installation's own rule of "this machine" (`PublicUrl::is_loopback`)
    /// decides what this plugin's loopback branch unlocks. A user name in front of the host is not
    /// loopback (`http://localhost:80@evil.example.com` is `evil.example.com`); any `127/8`
    /// address and a `.localhost` name are.
    #[test]
    fn only_a_loopback_installation_is_on_loopback() {
        assert!(!super::on_loopback(None));
        for (public_url, loopback) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost", false),
            ("http://localhost.evil.example.com", false),
            ("https://one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let url = ever_one_http_api::PublicUrl(public_url.into());
            assert_eq!(super::on_loopback(Some(&url)), loopback, "{public_url}");
        }
    }
}
