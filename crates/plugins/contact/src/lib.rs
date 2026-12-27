//! `contact` — `/contact?reason=` (spec 005 §2.2; rules R11, R18).
//!
//! A signed-in person sends a request (Enterprise sales by default). The lead is **stored first**
//! (`p_contact.leads`), then a notification is queued through the mail plugin to
//! `ONE_CONTACT_NOTIFY` — best effort: a mail outage never loses a lead. Five requests per account
//! per hour. Staff read leads at `GET /v1/contact/leads` (`admin:read`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::OnceLock;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, SignedIn};
use ever_one_mail_api::Message;
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginId, PluginManifest,
    PluginResult, Registrar, Registration,
};
use ever_one_staff_api::Staff;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("contact"),
    name: "Contact",
    version: "0.1.0",
    description: "Contact requests (Enterprise sales): stored leads and a notification email.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::JobsEnqueue,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_CONTACT_NOTIFY"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_024_400_000,
    name: "leads",
    sql: include_str!("../migrations/20261024400000_leads.sql"),
}];

/// Requests an account may send per hour.
const PER_HOUR: i64 = 5;

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    notify: Option<String>,
    staff: Staff,
    /// Seals queued mail (it carries links that sign people in).
    sealer: std::sync::Arc<ever_one_crypto::Sealer>,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// A request, with its limits.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lead {
    #[serde(default)]
    reason: Option<String>,
    first_name: String,
    last_name: String,
    email: String,
    company: String,
    #[serde(default)]
    employees: i64,
    #[serde(default)]
    servers: i64,
    #[serde(default)]
    kubernetes: bool,
    message: String,
}

impl Lead {
    /// Trims and checks every field; the reason defaults to `Enterprise`.
    ///
    /// # Errors
    /// [`OneError::Invalid`] naming the first bad field.
    pub fn validate(mut self) -> Result<Self, OneError> {
        let trim = |s: &mut String| *s = s.trim().to_owned();
        trim(&mut self.first_name);
        trim(&mut self.last_name);
        trim(&mut self.email);
        trim(&mut self.company);
        trim(&mut self.message);
        let reason: String = self
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or("Enterprise")
            .chars()
            .take(64)
            .collect();
        self.reason = Some(reason);
        let len = |s: &str, max: usize| !s.is_empty() && s.chars().count() <= max;
        if !len(&self.first_name, 100) || !len(&self.last_name, 100) {
            return Err(OneError::invalid("names are 1–100 characters"));
        }
        if !len(&self.email, 320) || !self.email.contains('@') || self.email.contains(' ') {
            return Err(OneError::invalid("a valid email is required"));
        }
        if !len(&self.company, 200) {
            return Err(OneError::invalid("the company is 1–200 characters"));
        }
        if !len(&self.message, 5000) {
            return Err(OneError::invalid("the message is 1–5000 characters"));
        }
        if !(0..=10_000_000).contains(&self.employees) || !(0..=10_000_000).contains(&self.servers)
        {
            return Err(OneError::invalid("counts are 0–10,000,000"));
        }
        Ok(self)
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// [`PER_HOUR`], counted under a per-account lock held until the caller's transaction ends:
/// parallel requests cannot all pass the check before any of them is stored.
async fn within_limit(tx: &mut sqlx::PgConnection, account: &str) -> ApiResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('contact:' || $1))")
        .bind(account)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let recent: i64 = sqlx::query(
        "SELECT count(*) AS n FROM p_contact.leads
          WHERE account_id = $1 AND created_at > now() - interval '1 hour'",
    )
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .try_get("n")
    .map_err(|e| ApiError::from(pg(e)))?;
    if recent >= PER_HOUR {
        return Err(ApiError::too_many(
            "several requests were sent in the last hour; we will be in touch",
        ));
    }
    Ok(())
}

async fn submit(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<Lead>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let lead = body.validate()?;
    let account = signed_in.account.to_string();
    let workspace = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal)
        .await
        .ok();
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    within_limit(&mut tx, &account).await?;
    let reason = lead.reason.clone().unwrap_or_default();
    let id = format!("lead_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_contact.leads
             (id, reason, first_name, last_name, email, company, employees, servers, kubernetes,
              message, account_id, workspace_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(&id)
    .bind(&reason)
    .bind(&lead.first_name)
    .bind(&lead.last_name)
    .bind(&lead.email)
    .bind(&lead.company)
    .bind(lead.employees)
    .bind(lead.servers)
    .bind(lead.kubernetes)
    .bind(&lead.message)
    .bind(&account)
    .bind(workspace.map(|w| w.to_string()))
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "contact.lead_created")
            .target(format!("lead:{id}"))
            .data(json!({ "reason": reason })),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("contact:{account}"),
            "contact.lead_created",
            json!({ "id": id, "reason": reason }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    if let Some(to) = &deps.notify {
        let subject = format!("New {reason} lead: {}", lead.company);
        let text = format!(
            "{} {} <{}>\nCompany: {}\nEmployees: {}\nServers: {}\nKubernetes: {}\n\n{}",
            lead.first_name,
            lead.last_name,
            lead.email,
            lead.company,
            lead.employees,
            lead.servers,
            if lead.kubernetes { "yes" } else { "no" },
            lead.message
        );
        let html = format!("<pre>{}</pre>", escape(&text));
        // Queued in the same transaction: the mail job retries; the lead is already safe.
        let job = Message {
            to: to.clone(),
            subject,
            html,
            text,
            tag: Some("contact".into()),
            ..Message::default()
        }
        .sealed_job(&deps.sealer)?;
        ever_one_db::enqueue_job(&mut tx, &job)
            .await
            .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": id, "reason": reason })),
    ))
}

/// Staff: the latest leads.
async fn leads(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Vec<Value>>> {
    deps.staff
        .require(&signed_in.principal, "admin:read")
        .await?;
    let rows = sqlx::query(
        "SELECT id, reason, first_name, last_name, email, company, employees, servers, kubernetes,
                message, created_at
           FROM p_contact.leads ORDER BY created_at DESC LIMIT 200",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    Ok(Json(
        rows.iter()
            .map(|r| {
                let at: time::OffsetDateTime = r
                    .try_get("created_at")
                    .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
                json!({
                    "id": r.try_get::<String, _>("id").unwrap_or_default(),
                    "reason": r.try_get::<String, _>("reason").unwrap_or_default(),
                    "name": format!("{} {}",
                        r.try_get::<String, _>("first_name").unwrap_or_default(),
                        r.try_get::<String, _>("last_name").unwrap_or_default()),
                    "email": r.try_get::<String, _>("email").unwrap_or_default(),
                    "company": r.try_get::<String, _>("company").unwrap_or_default(),
                    "employees": r.try_get::<i64, _>("employees").unwrap_or(0),
                    "servers": r.try_get::<i64, _>("servers").unwrap_or(0),
                    "kubernetes": r.try_get::<bool, _>("kubernetes").unwrap_or(false),
                    "message": r.try_get::<String, _>("message").unwrap_or_default(),
                    "created_at": at.format(&time::format_description::well_known::Rfc3339)
                        .unwrap_or_default(),
                })
            })
            .collect(),
    ))
}

/// The plugin.
#[derive(Default)]
pub struct ContactPlugin {
    deps: OnceLock<Deps>,
}

impl ContactPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for ContactPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_contact",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let notify = cx
            .config()
            .get("notify")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_CONTACT_NOTIFY").ok())
            .filter(|e| e.contains('@'));
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            notify,
            staff: r.get::<Staff>().unwrap_or_default(),
            sealer: r.require::<std::sync::Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
        });
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/contact")?])
    }
}

impl HttpSurface for ContactPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", post(submit))
            .route("/leads", get(leads))
            .with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Lead;

    fn lead(v: serde_json::Value) -> Result<Lead, ever_one_core::OneError> {
        serde_json::from_value::<Lead>(v).unwrap().validate()
    }

    #[test]
    fn leads_follow_labs_limits() {
        let ok = json!({ "first_name": " Ada ", "last_name": "L", "email": "ada@example.com",
                         "company": "Acme", "message": "Hi" });
        let l = lead(ok.clone()).unwrap();
        assert_eq!(l.reason.as_deref(), Some("Enterprise"));
        assert_eq!(l.first_name, "Ada");
        let mut bad = ok.clone();
        bad["email"] = json!("nope");
        assert!(lead(bad).is_err());
        let mut bad = ok.clone();
        bad["message"] = json!("x".repeat(5001));
        assert!(lead(bad).is_err());
        let mut bad = ok;
        bad["employees"] = json!(-1);
        assert!(lead(bad).is_err());
        assert_eq!(super::escape("<b>&"), "&lt;b&gt;&amp;");
    }
}
