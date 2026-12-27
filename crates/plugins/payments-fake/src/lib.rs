//! `payments-fake` — a payment provider for tests, demos and self-hosting without Stripe.
//!
//! Registers only with `{"enabled": true}` (or `ONE_PAYMENTS_FAKE=1`). Subscriptions, top-ups and
//! metered usage are kept in its own tables. A hosted checkout is a page under
//! `/v1/payments-fake/checkout/<session>` that completes on `POST …/complete` (a test, or a
//! person clicking "Pay"), after which the fake publishes the same hint a real provider's webhook
//! would (`payments.hint`), so billing converges exactly as it does with Stripe.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{Authorizer, Currency, Money, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, PublicUrl, SignedIn};
use ever_one_payments_api::{
    Checkout, PaymentsProvider, PaymentsProviders, ProviderEvent, SubscriptionSnapshot,
    SubscriptionStatus,
};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginId, PluginManifest,
    PluginResult, Registrar, Registration,
};
use serde_json::{Value, json};
use sqlx::Row;
use time::{Duration, OffsetDateTime};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("payments-fake"),
    name: "Fake payments",
    version: "0.1.0",
    description: "A payment provider for tests, demos and self-hosting without Stripe (opt-in).",
    capabilities: &[Capability::DbOwnSchema, Capability::PluginRoute],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_PAYMENTS_FAKE"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_022_210_000,
    name: "fake",
    sql: include_str!("../migrations/20261022210000_fake.sql"),
}];

/// The hint event a completed fake checkout publishes (what a webhook would say).
pub const HINT_EVENT: &str = "payments.hint";

#[derive(Clone)]
struct Fake {
    pool: PgPool,
    base: String,
    authorizer: Arc<dyn Authorizer>,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn id(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new().to_string().to_lowercase())
}

impl Fake {
    async fn snapshot(&self, customer: &str) -> Result<SubscriptionSnapshot, OneError> {
        let row = sqlx::query(
            "SELECT subscription_id, plan, status, period_start, period_end, cancel_at_period_end
               FROM p_payments_fake.customers WHERE id = $1",
        )
        .bind(customer)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?
        .ok_or_else(|| OneError::not_found("customer"))?;
        let status: String = row.try_get("status").map_err(pg)?;
        Ok(SubscriptionSnapshot {
            id: row.try_get("subscription_id").map_err(pg)?,
            plan: row.try_get("plan").map_err(pg)?,
            status: SubscriptionStatus::parse(&status).unwrap_or(SubscriptionStatus::None),
            current_period_start: row.try_get("period_start").map_err(pg)?,
            current_period_end: row.try_get("period_end").map_err(pg)?,
            cancel_at_period_end: row.try_get("cancel_at_period_end").map_err(pg)?,
        })
    }

    async fn session(
        &self,
        customer: &str,
        kind: &str,
        plan: Option<&str>,
        amount: Option<Money>,
        success_url: &str,
    ) -> Result<Checkout, OneError> {
        let session = id("cs_fake");
        sqlx::query(
            "INSERT INTO p_payments_fake.sessions (id, customer_id, kind, plan, amount_minor, success_url)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&session)
        .bind(customer)
        .bind(kind)
        .bind(plan)
        .bind(amount.map(Money::minor))
        .bind(success_url)
        .execute(&self.pool)
        .await
        .map_err(pg)?;
        Ok(Checkout {
            url: format!("{}/v1/payments-fake/checkout/{session}", self.base),
            id: session,
        })
    }
}

#[async_trait]
impl PaymentsProvider for Fake {
    fn id(&self) -> &'static str {
        "fake"
    }

    async fn ensure_customer(
        &self,
        workspace: WorkspaceId,
        _email: &str,
        _name: &str,
    ) -> Result<String, OneError> {
        let row = sqlx::query(
            "INSERT INTO p_payments_fake.customers (id, workspace_id) VALUES ($1, $2)
             ON CONFLICT (workspace_id) DO UPDATE SET workspace_id = EXCLUDED.workspace_id
             RETURNING id",
        )
        .bind(id("cus_fake"))
        .bind(workspace.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(pg)?;
        row.try_get("id").map_err(pg)
    }

    async fn checkout_plan(
        &self,
        customer: &str,
        plan: &str,
        success_url: &str,
        _cancel_url: &str,
    ) -> Result<Checkout, OneError> {
        self.session(customer, "plan", Some(plan), None, success_url)
            .await
    }

    async fn change_plan(
        &self,
        customer: &str,
        plan: &str,
    ) -> Result<SubscriptionSnapshot, OneError> {
        sqlx::query(
            "UPDATE p_payments_fake.customers SET plan = $2, status = 'active',
                 cancel_at_period_end = false WHERE id = $1",
        )
        .bind(customer)
        .bind(plan)
        .execute(&self.pool)
        .await
        .map_err(pg)?;
        self.snapshot(customer).await
    }

    async fn cancel(
        &self,
        customer: &str,
        at_period_end: bool,
    ) -> Result<SubscriptionSnapshot, OneError> {
        let sql = if at_period_end {
            "UPDATE p_payments_fake.customers SET cancel_at_period_end = true WHERE id = $1"
        } else {
            "UPDATE p_payments_fake.customers SET status = 'canceled', plan = 'hobby',
                 subscription_id = NULL WHERE id = $1"
        };
        sqlx::query(sql)
            .bind(customer)
            .execute(&self.pool)
            .await
            .map_err(pg)?;
        self.snapshot(customer).await
    }

    async fn portal_url(&self, customer: &str, _return_url: &str) -> Result<String, OneError> {
        Ok(format!("{}/v1/payments-fake/portal/{customer}", self.base))
    }

    async fn checkout_top_up(
        &self,
        customer: &str,
        amount: Money,
        success_url: &str,
        _cancel_url: &str,
    ) -> Result<Checkout, OneError> {
        self.session(customer, "topup", None, Some(amount), success_url)
            .await
    }

    async fn report_usage(
        &self,
        customer: &str,
        meter: &str,
        quantity: i64,
        identifier: &str,
        at: OffsetDateTime,
    ) -> Result<(), OneError> {
        sqlx::query(
            "INSERT INTO p_payments_fake.usage (identifier, customer_id, meter, quantity, at)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (identifier) DO NOTHING",
        )
        .bind(identifier)
        .bind(customer)
        .bind(meter)
        .bind(quantity)
        .bind(at)
        .execute(&self.pool)
        .await
        .map_err(pg)?;
        Ok(())
    }

    async fn grant_credit(
        &self,
        _customer: &str,
        _amount: Money,
        _reference: &str,
    ) -> Result<(), OneError> {
        // The platform's ledger is the record for this provider (R125).
        Ok(())
    }

    async fn credit_balance(&self, _customer: &str) -> Result<Option<Money>, OneError> {
        Ok(None)
    }

    async fn subscription(&self, customer: &str) -> Result<SubscriptionSnapshot, OneError> {
        self.snapshot(customer).await
    }

    fn verify_webhook(
        &self,
        _headers: &BTreeMap<String, String>,
        _body: &[u8],
        _now: OffsetDateTime,
    ) -> Result<ProviderEvent, OneError> {
        // The fake has no webhooks (its checkouts publish hints directly): acknowledge.
        Ok(ProviderEvent::Ignored)
    }
}

// ── the hosted checkout stand-in ────────────────────────────────────────────

async fn page(State(fake): State<Fake>, Path(session): Path<String>) -> ApiResult<Html<String>> {
    let row = sqlx::query(
        "SELECT kind, plan, amount_minor, completed_at FROM p_payments_fake.sessions WHERE id = $1",
    )
    .bind(&session)
    .fetch_optional(&fake.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .ok_or_else(|| ApiError::not_found("no such checkout"))?;
    let kind: String = row.try_get("kind").unwrap_or_default();
    let what = if kind == "plan" {
        format!(
            "the {} plan",
            row.try_get::<Option<String>, _>("plan")
                .ok()
                .flatten()
                .unwrap_or_default()
        )
    } else {
        let minor: i64 = row
            .try_get::<Option<i64>, _>("amount_minor")
            .ok()
            .flatten()
            .unwrap_or(0);
        format!(
            "a {} top-up",
            Money::from_minor(minor, Currency::Usd).to_display()
        )
    };
    Ok(Html(format!(
        "<!doctype html><meta charset=utf-8><title>Fake checkout</title>\
         <body style=\"font-family:system-ui;max-width:32rem;margin:4rem auto\">\
         <h1>Fake checkout</h1><p>Pay for {what}? No money moves: this is the test provider.</p>\
         <button id=pay type=button>Pay</button><p id=out></p>\
         <script>document.getElementById('pay').onclick=async()=>{{\
         const c=(document.cookie.match(/(?:^|; )one_csrf=([^;]*)/)||[])[1]||'';\
         const r=await fetch('/v1/payments-fake/checkout/{session}/complete',\
         {{method:'POST',headers:{{'x-one-csrf':decodeURIComponent(c)}}}});\
         const j=await r.json().catch(()=>({{}}));\
         if(r.ok&&j.redirect){{location.href=j.redirect}}\
         else{{document.getElementById('out').textContent=j.detail||'Could not complete.'}}}};\
         </script></body>"
    )))
}

async fn complete(
    State(fake): State<Fake>,
    signed_in: SignedIn,
    Path(session): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    // Only someone who may manage the team's billing completes its checkout, as on a real
    // provider's page (security walkthrough T12): an id alone grants nothing.
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT c.workspace_id FROM p_payments_fake.sessions s
           JOIN p_payments_fake.customers c ON c.id = s.customer_id
          WHERE s.id = $1",
    )
    .bind(&session)
    .fetch_optional(&fake.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    let Some(workspace) = owner.and_then(|w| w.parse::<WorkspaceId>().ok()) else {
        return Err(ApiError::conflict(
            "this checkout is unknown or already completed",
        ));
    };
    fake.authorizer
        .authorize(&signed_in.principal, workspace, "billing:manage")
        .await?;
    let mut tx = fake.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    let row = sqlx::query(
        "UPDATE p_payments_fake.sessions SET completed_at = now()
          WHERE id = $1 AND completed_at IS NULL
          RETURNING customer_id, kind, plan, amount_minor, success_url",
    )
    .bind(&session)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .ok_or_else(|| ApiError::conflict("this checkout is unknown or already completed"))?;
    let customer: String = row
        .try_get("customer_id")
        .map_err(|e| ApiError::from(pg(e)))?;
    let kind: String = row.try_get("kind").map_err(|e| ApiError::from(pg(e)))?;
    let workspace: String =
        sqlx::query("SELECT workspace_id FROM p_payments_fake.customers WHERE id = $1")
            .bind(&customer)
            .fetch_one(&mut *tx)
            .await
            .and_then(|r| r.try_get("workspace_id"))
            .map_err(|e| ApiError::from(pg(e)))?;
    let hint = if kind == "plan" {
        let plan: Option<String> = row.try_get("plan").map_err(|e| ApiError::from(pg(e)))?;
        sqlx::query(
            "UPDATE p_payments_fake.customers SET plan = $2, status = 'active',
                 subscription_id = COALESCE(subscription_id, $3), period_start = $5,
                 period_end = $4,
                 cancel_at_period_end = false
              WHERE id = $1",
        )
        .bind(&customer)
        .bind(plan.unwrap_or_else(|| "pro".into()))
        .bind(id("sub_fake"))
        .bind(OffsetDateTime::now_utc() + Duration::days(30))
        // The application's clock, as billing's own periods and usage use it.
        .bind(OffsetDateTime::now_utc())
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
        json!({ "provider": "fake", "id": id("evt_fake"), "customer": customer, "kind": "subscription" })
    } else {
        let minor: Option<i64> = row
            .try_get("amount_minor")
            .map_err(|e| ApiError::from(pg(e)))?;
        json!({ "provider": "fake", "id": id("evt_fake"), "customer": customer, "kind": "top_up",
                "session": session, "amount_minor": minor.unwrap_or(0) })
    };
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(format!("billing:{workspace}"), HINT_EVENT, hint),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    let success: String = row.try_get("success_url").unwrap_or_default();
    Ok((
        StatusCode::OK,
        Json(json!({ "completed": session, "redirect": success })),
    ))
}

/// The plugin.
#[derive(Default)]
pub struct FakePaymentsPlugin {
    fake: OnceLock<Option<Fake>>,
}

impl FakePaymentsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FakePaymentsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_payments_fake",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_PAYMENTS_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            let _ = self.fake.set(None);
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(
            cx.resources(),
            MANIFEST.id,
            "ONE_PAYMENTS_FAKE",
        )?;
        let r = cx.resources();
        let fake = Fake {
            authorizer: r.require::<Arc<dyn Authorizer>>(MANIFEST.id)?,
            pool: r.require::<PgPool>(MANIFEST.id)?,
            base: r.get::<PublicUrl>().map_or_else(
                || "http://localhost:8970".into(),
                |u| u.0.trim_end_matches('/').to_owned(),
            ),
        };
        r.require::<PaymentsProviders>(MANIFEST.id)?
            .register(Arc::new(fake.clone()));
        let _ = self.fake.set(Some(fake));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for FakePaymentsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(fake)) = self.fake.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/checkout/{session}", get(page))
            .route("/checkout/{session}/complete", post(complete))
            .with_state(fake)
    }
}
