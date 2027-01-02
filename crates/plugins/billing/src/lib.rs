//! `billing` — plans, metered usage, the spend cap and the gates (spec 004, spec 013; spec 001 D18;
//! rules R25, R30–R37, R68, R76, R120–R127, R140, R152).
//!
//! - **Plans** come from configuration (Hobby, Pro, Enterprise by default), with no flat price. A
//!   new workspace is on Hobby with no card (R31). Entitlements are derived from plan + status +
//!   usage, never stored. An installation that sells nothing has no plan limits
//!   (`Settings::plans_apply`): every feature is open, and usage is only measured.
//! - **Usage** is time only (D18): machine time arrives through the `Metering`
//!   slot once per finished piece of work, deduplicated by id (R33); **builder time** is rolled up
//!   here from the app's heartbeat ([`builders`], R30); the **BYO control plane** is accrued here
//!   from compute's node time ([`control_plane`], R123). All of it is reported to the payment
//!   provider's meters.
//! - **The spend cap** (default $100) alerts at 75 % and, once reached, pauses new metered work —
//!   console and task starts, AI calls, builder time, BYO servers and clouds — until it is raised
//!   (R34). Reads, Git, sites and re-points keep working (R4, R152). `past_due` keeps full access
//!   (R35); a cancelled subscription falls back to Hobby (R126).
//! - **Payments** go through whichever `PaymentsProvider` is configured. Provider deliveries are
//!   hints: billing converges by re-reading the subscription (R36). Webhooks arrive at
//!   `/v1/hooks/payments/{provider}` and the legacy `/api/webhooks/stripe` (R140).
//! - **Prepaid credit** (top-ups at face value, R125) is recorded by the provider when it can,
//!   otherwise by the platform's double-entry ledger, and drawn when a period closes.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod builders;
mod control_plane;
pub mod plans;
mod staff;
mod store;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ever_one_billing_api::{
    BillingGate, BillingGates, GatedWork, Meter, Metering, Standing, UsageEvent, UsageRecorder,
};
use ever_one_core::{Currency, Event, Money, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{OutboxWriter, PgPool};
use ever_one_deploy_api::{DeployGate, DeployGates, GatedAction};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, PublicUrl, TopicAccess, TopicRule,
};
use ever_one_ledger::PlatformEntity;
use ever_one_payments_api::{
    HintKind, PaymentsProvider, PaymentsProviders, ProviderEvent, SubscriptionSnapshot,
    SubscriptionStatus,
};
use ever_one_plugin_api::{
    Capability, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration,
    Schedule,
};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::control_plane::ControlPlanePrices;
use crate::plans::{Line, Plan, Position, Rate, Rates};
use crate::store::{Account, live, pg};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("billing"),
    name: "Billing",
    version: "0.1.0",
    description: "Plans, metered usage, the spend cap and the billing gates (time only: machine and builder time, spec 001 D18).",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::MoneyPropose,
    ],
    permissions: &["billing:read", "billing:manage"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_022_220_000,
        name: "billing",
        sql: include_str!("../migrations/20261022220000_billing.sql"),
    },
    Migration {
        version: 20_261_023_300_000,
        name: "billable",
        sql: include_str!("../migrations/20261023300000_billable.sql"),
    },
    Migration {
        version: 20_261_023_500_000,
        name: "credit_pass",
        sql: include_str!("../migrations/20261023500000_credit_pass.sql"),
    },
    Migration {
        version: 20_261_025_300_000,
        name: "holds",
        sql: include_str!("../migrations/20261025300000_holds.sql"),
    },
    Migration {
        version: 20_261_028_100_000,
        name: "time_billing",
        sql: include_str!("../migrations/20261028100000_time_billing.sql"),
    },
    Migration {
        version: 20_261_028_100_100,
        name: "node_minutes_since",
        sql: include_str!("../migrations/20261028100100_node_minutes_since.sql"),
    },
];

const REPORT_JOB: &str = "billing.report_usage";
const PERIODS_JOB: &str = "billing.close_periods";
const PASS_JOB: &str = "billing.pass_credit";
/// The event a provider without webhooks (the fake) publishes for a completed checkout.
const HINT_EVENT: &str = "payments.hint";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The provider id to use (`stripe`, `fake`); the last registered when unset. Naming one
    /// keeps the plan limits even while it is not configured.
    provider: Option<String>,
    /// Replaces the default catalogue (must include `hobby`), and applies without a provider too.
    plans: Option<Vec<Plan>>,
    /// Overage rates per meter, micro-USD per unit (a whole number or an exact ratio).
    rates: Rates,
    /// The BYO cloud/Kubernetes control plane's prices (spec 013: $3/node/month by the hour,
    /// $10/cluster minimum).
    control_plane: ControlPlanePrices,
    /// A new workspace's spend cap, cents ($100).
    default_cap_minor: i64,
    /// The alert threshold, percent of the limit (75).
    alert_percent: i64,
    /// The legal entity that is merchant of record (stamped on every ledger entry).
    platform_entity: String,
    /// Top-up bounds, cents.
    top_up_min_minor: i64,
    top_up_max_minor: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: None,
            plans: None,
            rates: Rates::default(),
            control_plane: ControlPlanePrices::default(),
            default_cap_minor: 10_000,
            alert_percent: 75,
            platform_entity: "ever-technologies-ltd".into(),
            top_up_min_minor: 500,
            top_up_max_minor: 1_000_000,
        }
    }
}

impl Settings {
    /// Whether plan limits apply: the installation sells something, or its operator wrote the
    /// terms. A provider that is named but not registered counts, so an installation that sells
    /// does not lose its limits with a missing key.
    fn plans_apply(&self, provider_registered: bool) -> bool {
        let provider_named = self.provider.is_some();
        let own_plans = self.plans.is_some();
        let own_rates = self.rates != Rates::default();
        let own_cluster_prices = self.control_plane != ControlPlanePrices::default();
        provider_registered || provider_named || own_plans || own_rates || own_cluster_prices
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let s: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if let Some(plans) = &s.plans
        && !plans.iter().any(|p| p.key == plans::HOBBY)
    {
        return Err(PluginError::config(
            MANIFEST.id,
            "the plan catalogue must include `hobby` (R31: every workspace starts there)",
        ));
    }
    if !(1..=100).contains(&s.alert_percent) || s.default_cap_minor < 0 {
        return Err(PluginError::config(
            MANIFEST.id,
            "alert_percent is 1–100 and default_cap_minor is not negative",
        ));
    }
    // Spec 001 D18 (spec 013): time only. A flat plan price, an AI markup or a malformed rate
    // would bill something other than time, so the installation refuses to start with one.
    for plan in s.plans.iter().flatten() {
        if plan.price_minor.is_some_and(|m| m > 0) {
            return Err(PluginError::config(
                MANIFEST.id,
                format!(
                    "spec 001 D18: plans carry no flat price; charge by time (plan `{}` has price_minor {})",
                    plan.key,
                    plan.price_minor.unwrap_or_default()
                ),
            ));
        }
        if plan.builder_hour_micro_usd < 0 {
            return Err(PluginError::config(
                MANIFEST.id,
                format!(
                    "plan `{}`: builder_hour_micro_usd is not negative",
                    plan.key
                ),
            ));
        }
    }
    if s.rates.ai_cost_micro_usd != Rate::Whole(1) {
        return Err(PluginError::config(
            MANIFEST.id,
            "R124: AI is passed through at cost (rates.ai_cost_micro_usd must be 1)",
        ));
    }
    if let Some((name, _)) = s.rates.all().into_iter().find(|(_, r)| !r.is_valid()) {
        return Err(PluginError::config(
            MANIFEST.id,
            format!("rates.{name}: a rate is not negative, and a ratio's `per` is positive"),
        ));
    }
    let cp = &s.control_plane;
    if cp.hours_per_month <= 0 || cp.node_month_minor < 0 || cp.cluster_minimum_minor < 0 {
        return Err(PluginError::config(
            MANIFEST.id,
            "control_plane: hours_per_month is positive and the prices are not negative",
        ));
    }
    PlatformEntity::new(s.platform_entity.clone())
        .map_err(|e| PluginError::config(MANIFEST.id, e))?;
    Ok(s)
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    providers: PaymentsProviders,
    settings: Arc<Settings>,
    /// The plans this installation sells.
    sold: Arc<Vec<Plan>>,
    /// The plans when it sells nothing.
    open: Arc<Vec<Plan>>,
    entity: PlatformEntity,
    public: String,
    staff: ever_one_staff_api::Staff,
}

impl Deps {
    fn provider_for(&self, account: &Account) -> Option<Arc<dyn PaymentsProvider>> {
        match &account.provider {
            Some(id) => self.providers.pick(Some(id)),
            None => self.providers.pick(self.settings.provider.as_deref()),
        }
    }

    /// The plans that apply. Asked each time: a provider registers after billing has started.
    fn catalogue(&self) -> &[Plan] {
        let provider_registered = self.providers.pick(None).is_some();
        if self.settings.plans_apply(provider_registered) {
            &self.sold
        } else {
            &self.open
        }
    }

    async fn account(&self, workspace: WorkspaceId) -> Result<Account, OneError> {
        store::account(&self.pool, workspace, self.settings.default_cap_minor).await
    }
}

// ── the derived view ────────────────────────────────────────────────────────

/// Everything about a workspace's billing right now (R32: derived, never stored).
struct View {
    account: Account,
    plan: Plan,
    lines: Vec<Line>,
    credit_minor: i64,
    /// Everything spent this period, AI included (Hobby's pause test leaves AI out).
    full_spent_minor: i64,
    position: Position,
}

async fn view(deps: &Deps, workspace: WorkspaceId) -> Result<View, OneError> {
    let account = deps.account(workspace).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let used = store::used(&mut conn, workspace, account.period_start, None).await?;
    // The platform's ledger is the record of prepaid credit under every provider: a period's
    // draw is passed on to the provider as invoice credit (paid plans) when the period closes.
    let credit_minor = store::ledger_credit(&mut conn, workspace).await?;
    drop(conn);
    Ok(derive(
        account,
        &used,
        credit_minor,
        deps.catalogue(),
        &deps.settings,
    ))
}

/// The view of an account from what it used and its prepaid credit, on the plans of `catalogue`.
fn derive(
    account: Account,
    used: &BTreeMap<Meter, i64>,
    credit_minor: i64,
    catalogue: &[Plan],
    settings: &Settings,
) -> View {
    let plan = plans::effective(catalogue, &account.plan, account.status).clone();
    let (lines, mut spent) = plans::spend(&plan, &settings.rates, used);
    let full_spent_minor = spent;
    if !plan.is_paid() {
        // On Hobby, model calls past the allowance run on credit only (the gate stops them
        // without it), so AI overage beyond the credit never pauses the team's other work.
        let ai = lines
            .iter()
            .find(|l| l.meter == Meter::AiCostMicroUsd)
            .map_or(0, |l| l.overage_minor);
        spent -= ai;
    }
    // A subscription state left from an earlier provider pauses nothing on an unlimited plan.
    let status = if plan.unlimited {
        SubscriptionStatus::None
    } else {
        account.status
    };
    let position = plans::position(
        status,
        plan.is_paid(),
        account.cap_minor,
        credit_minor,
        spent,
        settings.alert_percent,
    );
    View {
        account,
        plan,
        lines,
        credit_minor,
        full_spent_minor,
        position,
    }
}

fn dollars(minor: i64) -> String {
    Money::from_minor(minor, Currency::Usd).to_display()
}

/// Why metered work is refused, and how to resolve it (`None` when it may proceed).
fn refusal(v: &View) -> Option<String> {
    match v.position.standing {
        Standing::TrialPaused => Some(
            "this team's trial has ended and it is paused: add a payment method in Settings → \
             Billing to resume (nothing was deleted)"
                .into(),
        ),
        Standing::PausedByCap if v.plan.is_paid() => Some(format!(
            "this team reached its spend cap ({}) for this period: new metered work (runner, \
             builder time, BYO servers and clouds) is paused until the cap is raised in Settings \
             → Billing (sites keep serving)",
            dollars(v.account.cap_minor)
        )),
        Standing::PausedByCap => Some(
            "this team used the Hobby plan's included time for this period: new metered work \
             (runner, builder time, BYO servers and clouds) is paused; upgrade to Pro or add \
             credit in Settings → Billing to continue (sites keep serving)"
                .into(),
        ),
        _ => None,
    }
}

// ── gates and metering ──────────────────────────────────────────────────────

#[derive(Clone)]
struct Gate(Deps);

#[async_trait]
impl BillingGate for Gate {
    async fn plan(&self, workspace: WorkspaceId) -> Result<Option<String>, OneError> {
        Ok(Some(view(&self.0, workspace).await?.plan.key.clone()))
    }

    async fn limit(&self, workspace: WorkspaceId, name: &str) -> Result<Option<i64>, OneError> {
        Ok(view(&self.0, workspace)
            .await?
            .plan
            .limits
            .get(name)
            .copied())
    }

    async fn check(&self, workspace: WorkspaceId, work: GatedWork) -> Result<(), OneError> {
        // A team on hold (staff, spec 006 decision 8) starts no new work. Only *starts* are held:
        // `ManagedServer`, `ByoMeter` and `ByoCloud` also ask whether existing servers may keep
        // running and be metered, and a hold must never get a team's servers removed or its usage
        // dropped.
        if matches!(
            work,
            GatedWork::TaskStart | GatedWork::ConsoleStart | GatedWork::AiCall
        ) {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            if staff::held(&mut conn, workspace).await? {
                return Err(OneError::forbidden(staff::HELD));
            }
        }
        allowed(&view(&self.0, workspace).await?, work)
    }
}

/// Whether `work` may start, by the team's plan and standing.
fn allowed(v: &View, work: GatedWork) -> Result<(), OneError> {
    if v.plan.unlimited {
        return Ok(());
    }
    // R120: BYO servers and connected clouds come with Pro; managed servers need a paid plan.
    if work == GatedWork::ByoMeter && !v.plan.has("byo_servers") {
        return Err(OneError::forbidden(format!(
            "BYO servers need the Pro plan (this team is on {})",
            v.plan.name
        )));
    }
    // Spec 013: a connected cloud is a cluster paying the control-plane charge.
    if work == GatedWork::ByoCloud && !v.plan.has("byo_clouds") {
        return Err(OneError::forbidden(format!(
            "Connected clouds need the Pro plan (this team is on {})",
            v.plan.name
        )));
    }
    // R24, R120: plan features asked for by name, with no standing check (turning them on
    // starts no metered work).
    for (gated, feature, what) in [
        (GatedWork::Sso, "sso", "Requiring single sign-on"),
        (
            GatedWork::ByoKubernetes,
            "byo_kubernetes",
            "Bringing your own Kubernetes cluster",
        ),
    ] {
        if work == gated {
            return if v.plan.has(feature) {
                Ok(())
            } else {
                Err(OneError::forbidden(format!(
                    "{what} needs the Enterprise plan (this team is on {})",
                    v.plan.name
                )))
            };
        }
    }
    if work == GatedWork::ManagedServer {
        // Whether the team may have managed servers at all (its plan); standing is asked
        // separately (`TaskStart`) before one is created.
        return if v.plan.is_paid() {
            Ok(())
        } else {
            Err(OneError::forbidden(format!(
                "managed servers need a paid plan (this team is on {})",
                v.plan.name
            )))
        };
    }
    // On Hobby, model calls past the included allowance need prepaid credit.
    let ai_used = v
        .lines
        .iter()
        .find(|l| l.meter == Meter::AiCostMicroUsd)
        .map_or(0, |l| l.used);
    let ai_included = v
        .plan
        .included
        .get(&Meter::AiCostMicroUsd)
        .copied()
        .unwrap_or(0);
    if work == GatedWork::AiCall
        && !v.plan.is_paid()
        && ai_used >= ai_included
        && v.full_spent_minor >= v.credit_minor
    {
        return Err(OneError::forbidden(
            "on Hobby, the assistant uses prepaid credit: add credit (or upgrade) in Settings → \
             Billing",
        ));
    }
    match refusal(v) {
        Some(reason) => Err(OneError::forbidden(reason)),
        None => Ok(()),
    }
}

#[async_trait]
impl DeployGate for Gate {
    async fn check(&self, workspace: WorkspaceId, action: GatedAction) -> Result<(), OneError> {
        match action {
            // A re-point runs no compute and the site keeps serving (R76 consults; R152 allows).
            GatedAction::Repoint => Ok(()),
            GatedAction::Deploy => BillingGate::check(self, workspace, GatedWork::TaskStart).await,
        }
    }
}

#[derive(Clone)]
struct Recorder(Deps);

/// Builder time and the control-plane charge are derived by billing itself (spec 013): no
/// producer may record them, so none can bill a seat or a fee by injecting one.
fn producer_may_record(event: &UsageEvent) -> Result<(), OneError> {
    match event.meter {
        Meter::BuilderSeconds | Meter::ControlPlaneCents => Err(OneError::invalid(
            "this meter is derived by billing (spec 013)",
        )),
        _ => Ok(()),
    }
}

#[async_trait]
impl UsageRecorder for Recorder {
    async fn record(&self, event: UsageEvent) -> Result<(), OneError> {
        producer_may_record(&event)?;
        if event.quantity <= 0 {
            return Ok(());
        }
        let deps = &self.0;
        let account = deps.account(event.workspace).await?;
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        // A deleted team's late usage is not recorded (its final invoice is already out, R37).
        let fresh = store::record_tx(&mut conn, &account, deps.catalogue(), &event, false).await?;
        drop(conn);
        if fresh {
            notice(deps, event.workspace).await?;
        }
        Ok(())
    }
}

/// After usage or a change: the once-per-period alert and pause notices, and a refresh signal.
async fn notice(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    let v = view(deps, workspace).await?;
    let topic = format!("billing:{workspace}");
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let period = v.account.period_start;
    if v.position.alert {
        let first = sqlx::query(
            "UPDATE p_billing.accounts SET alerted_period = $2
              WHERE workspace_id = $1 AND alerted_period IS DISTINCT FROM $2",
        )
        .bind(workspace.to_string())
        .bind(period)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected()
            == 1;
        if first {
            OutboxWriter::append(
                &mut tx,
                &PendingEvent::new(
                    topic.clone(),
                    "billing.cap_alert",
                    json!({ "percent": v.position.percent, "spent_minor": v.position.spent_minor,
                            "limit_minor": v.position.limit_minor }),
                ),
            )
            .await
            .map_err(OneError::from)?;
        }
    }
    if v.position.standing == Standing::PausedByCap {
        let first = sqlx::query(
            "UPDATE p_billing.accounts SET paused_period = $2
              WHERE workspace_id = $1 AND paused_period IS DISTINCT FROM $2",
        )
        .bind(workspace.to_string())
        .bind(period)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected()
            == 1;
        if first {
            OutboxWriter::append(
                &mut tx,
                &PendingEvent::new(
                    topic.clone(),
                    "billing.paused",
                    json!({ "reason": refusal(&v).unwrap_or_default() }),
                ),
            )
            .await
            .map_err(OneError::from)?;
        }
    }
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            topic,
            "billing.updated",
            json!({ "standing": v.position.standing, "plan": v.plan.key,
                    "status": v.account.status.as_str() }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

// ── converging on the provider (R36) ────────────────────────────────────────

/// Rolls a team's builder minutes and settles its node time, so every minute reaches the period
/// before it closes, and its final invoice (spec 013 decision 14). A failure leaves the period
/// open, so the close retries.
async fn flush(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    builders::roll_fully(deps, workspace).await?;
    control_plane::settle_fully(deps, workspace).await
}

/// Applies what the provider says: plan, status, period. A period that changes (an upgrade, a
/// renewal, a lapse) closes the old one first, so usage is never billed twice or lost; a renewal
/// closes only after the grace, like the scheduled close.
async fn apply_snapshot(
    deps: &Deps,
    account: &Account,
    snap: &SubscriptionSnapshot,
) -> Result<(), OneError> {
    let now = OffsetDateTime::now_utc();
    let (mut start, mut end) = match (snap.current_period_start, snap.current_period_end) {
        (Some(s), Some(e)) if live(snap.status) && e > s => (s, e),
        _ if live(account.status) && !live(snap.status) => (now, store::next_month(now)),
        _ => (account.period_start, account.period_end),
    };
    let new_plan = if live(snap.status) {
        snap.plan.as_str()
    } else {
        plans::HOBBY
    };
    let both_live = live(account.status) && live(snap.status);
    if both_live && new_plan != account.plan && start <= account.period_start {
        // A plan change inside a period closes it now: the old plan's allowance prices what came
        // before, the new plan's what comes after (spec 004 decision 11).
        start = now;
    } else if both_live && new_plan == account.plan && start < account.period_start {
        // The provider's period began before our split at a plan change: keep the split.
        start = account.period_start;
    }
    if both_live
        && new_plan == account.plan
        && start > account.period_start
        && now < start + store::CLOSE_GRACE
    {
        // A renewal: usage dated before the boundary may still be on its way, so the old period
        // stays open until the grace has passed (the scheduled close then converges again).
        start = account.period_start;
        end = account.period_end;
    }
    if start > account.period_start {
        flush(deps, account.workspace).await?;
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if start > account.period_start {
        store::close_period(
            &mut tx,
            &deps.entity,
            deps.catalogue(),
            &deps.settings.rates,
            &deps.settings.control_plane,
            account,
            start.min(now),
        )
        .await?;
    }
    if start <= account.period_start && end != account.period_end {
        // The same period, with a new end (a close that fell back to a calendar month and the
        // provider's real date, or a trial extended in place): its control-plane accruals follow
        // it, so the cluster's minimum is never charged a second time in one period.
        store::rekey_period(&mut tx, account.workspace, account.period_end, end).await?;
    }
    sqlx::query(
        "UPDATE p_billing.accounts
            SET plan = $2, status = $3, subscription_id = $4, period_start = $5, period_end = $6,
                cancel_at_period_end = $7, provider_credit_minor = NULL, synced_at = now(),
                updated_at = now()
          WHERE workspace_id = $1",
    )
    .bind(account.workspace.to_string())
    .bind(new_plan)
    .bind(snap.status.as_str())
    .bind(&snap.id)
    .bind(start)
    .bind(end)
    .bind(snap.cancel_at_period_end)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    // Outside the ledger's lock; a failure is retried by the pass job.
    if let Err(e) = pass_credit(deps, Some(account.workspace)).await {
        tracing::warn!(workspace = %account.workspace, error = %e, "billing: credit pass deferred");
    }
    notice(deps, account.workspace).await
}

/// Closes the current period now (before an immediate cancel's final invoice), and passes its
/// credit draw to the provider first.
async fn close_now(deps: &Deps, account: &Account) -> Result<(), OneError> {
    let now = OffsetDateTime::now_utc();
    if now <= account.period_start {
        return Ok(());
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    store::close_period(
        &mut tx,
        &deps.entity,
        deps.catalogue(),
        &deps.settings.rates,
        &deps.settings.control_plane,
        account,
        now,
    )
    .await?;
    sqlx::query(
        "UPDATE p_billing.accounts SET period_start = $2, updated_at = now()
          WHERE workspace_id = $1 AND period_start = $3",
    )
    .bind(account.workspace.to_string())
    .bind(now)
    .bind(account.period_start)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    pass_credit(deps, Some(account.workspace)).await.map(|_| ())
}

/// Reports everything billable for one team before its final invoice: page after page until none
/// is left. Rows that cannot be reported now (no provider configured for them) or a drain that
/// takes too long fail the call, so a cancel never cuts the final invoice with usage still
/// unreported; it is retried instead.
async fn report_all(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    let started = std::time::Instant::now();
    loop {
        let (selected, done) = report_page(deps, Some(workspace)).await?;
        if selected == 0 {
            return Ok(());
        }
        if done == 0 || started.elapsed() >= Duration::from_secs(600) {
            return Err(OneError::Upstream {
                service: "payments".into(),
                message: format!(
                    "{selected} usage rows of this team are not reported yet; try again shortly"
                ),
            });
        }
    }
}

/// Re-reads a customer's subscription and applies it.
async fn converge(
    deps: &Deps,
    provider: &Arc<dyn PaymentsProvider>,
    account: &Account,
) -> Result<(), OneError> {
    let Some(customer) = &account.customer else {
        return Ok(());
    };
    let snap = provider.subscription(customer).await?;
    apply_snapshot(deps, account, &snap).await
}

/// Passes closed paid periods' credit draws to the provider as invoice credit, once each (the
/// reference is the period, so a retry never grants twice). One team's failure never holds up
/// another's. Hobby draws stay in the ledger.
async fn pass_credit(deps: &Deps, workspace: Option<WorkspaceId>) -> Result<usize, OneError> {
    let rows = sqlx::query(
        "SELECT p.workspace_id, p.period_start, p.credit_drawn_minor, a.provider, a.customer_id
           FROM p_billing.periods p JOIN p_billing.accounts a ON a.workspace_id = p.workspace_id
          WHERE p.paid AND p.credit_drawn_minor > 0 AND p.credit_passed_at IS NULL
            AND a.customer_id IS NOT NULL AND ($1::text IS NULL OR p.workspace_id = $1)
          ORDER BY p.closed_at LIMIT 100",
    )
    .bind(workspace.map(|w| w.to_string()))
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut passed = 0;
    for r in rows {
        let ws: String = r.try_get("workspace_id").map_err(pg)?;
        let start: OffsetDateTime = r.try_get("period_start").map_err(pg)?;
        let minor: i64 = r.try_get("credit_drawn_minor").map_err(pg)?;
        let provider_id: Option<String> = r.try_get("provider").map_err(pg)?;
        let customer: String = r.try_get("customer_id").map_err(pg)?;
        let Some(provider) = provider_id.and_then(|p| deps.providers.pick(Some(&p))) else {
            continue;
        };
        let reference = format!("{ws}:{}", start.unix_timestamp());
        match provider
            .grant_credit(
                &customer,
                Money::from_minor(minor, Currency::Usd),
                &reference,
            )
            .await
        {
            Ok(()) => {
                sqlx::query(
                    "UPDATE p_billing.periods SET credit_passed_at = now()
                      WHERE workspace_id = $1 AND period_start = $2",
                )
                .bind(&ws)
                .bind(start)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
                passed += 1;
            }
            Err(e) => {
                tracing::warn!(workspace = %ws, error = %e, "billing: credit not passed yet");
            }
        }
    }
    Ok(passed)
}

/// Acts on a provider hint once (a replayed delivery is acknowledged and skipped).
async fn handle_hint(
    deps: &Deps,
    provider: &Arc<dyn PaymentsProvider>,
    id: &str,
    customer: &str,
    kind: &HintKind,
) -> Result<(), OneError> {
    let seen =
        sqlx::query("SELECT 1 FROM p_billing.provider_events WHERE provider = $1 AND id = $2")
            .bind(provider.id())
            .bind(id)
            .fetch_optional(&deps.pool)
            .await
            .map_err(pg)?
            .is_some();
    if seen {
        return Ok(());
    }
    let Some(account) = store::account_by_customer(&deps.pool, provider.id(), customer).await?
    else {
        // Not one of ours (another installation sharing the provider account): acknowledge.
        return Ok(());
    };
    let label = match kind {
        HintKind::Subscription => {
            converge(deps, provider, &account).await?;
            "subscription"
        }
        HintKind::TopUp { session, amount } => {
            if !amount.is_positive() {
                return Err(OneError::invalid("a top-up must be positive"));
            }
            // The ledger is the record (idempotent per checkout session); the provider is told
            // only when a period's draw becomes invoice credit.
            let mut tx = deps.pool.begin().await.map_err(pg)?;
            store::post_top_up(
                &mut tx,
                &deps.entity,
                provider.id(),
                account.workspace,
                *amount,
                session,
            )
            .await?;
            tx.commit().await.map_err(pg)?;
            notice(deps, account.workspace).await?;
            "top_up"
        }
        HintKind::TrialEnding => "trial_ending",
    };
    sqlx::query(
        "INSERT INTO p_billing.provider_events (provider, id, kind) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(provider.id())
    .bind(id)
    .bind(label)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Hints published as events by providers without webhooks (the fake).
struct Hints(Deps);

#[async_trait]
impl EventConsumer for Hints {
    fn name(&self) -> &'static str {
        "billing.hints"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == HINT_EVENT
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let d = &event.data;
        let text = |k: &str| {
            d.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let (provider_id, id, customer) = (text("provider"), text("id"), text("customer"));
        let Some(provider) = self.0.providers.pick(Some(&provider_id)) else {
            // Retried (then dead-lettered), never silently dropped: an instance that lacks the
            // provider must not consume the hint another instance can act on.
            return Err(OneError::NotConfigured(format!(
                "a `{provider_id}` payment hint, but that provider is not configured here"
            )));
        };
        let kind = match text("kind").as_str() {
            "subscription" => HintKind::Subscription,
            "top_up" => HintKind::TopUp {
                session: text("session"),
                amount: Money::from_minor(
                    d.get("amount_minor").and_then(Value::as_i64).unwrap_or(0),
                    Currency::Usd,
                ),
            },
            "trial_ending" => HintKind::TrialEnding,
            _ => return Ok(()),
        };
        handle_hint(&self.0, &provider, &id, &customer, &kind).await
    }
}

/// Usage from the producers' durable events (R33: recorded once, at the source's end, never
/// dropped): finished tasks and console sessions (runner time), model calls (AI at cost) and
/// serving time (hosting minutes).
struct Usage(Deps);

/// The events billing meters, and the meter each feeds.
const METERED: [(&str, Meter, &str, &str); 7] = [
    ("task.finished", Meter::RunnerSeconds, "seconds", "task"),
    (
        "console.session_ended",
        Meter::RunnerSeconds,
        "seconds",
        "console",
    ),
    (
        "assistant.usage",
        Meter::AiCostMicroUsd,
        "cost_micro_usd",
        "assistant",
    ),
    // R110: what a console session's agent spent (not sent under BYOK).
    (
        "console.ai_usage",
        Meter::AiCostMicroUsd,
        "cost_micro_usd",
        "console-ai",
    ),
    (
        "hosting.serving",
        Meter::HostingMinutes,
        "minutes",
        "hosting",
    ),
    (
        "compute.byo_minutes",
        Meter::ByoServerMinutes,
        "minutes",
        "compute",
    ),
    (
        "compute.node_minutes",
        Meter::NodeMinutes,
        "minutes",
        "compute",
    ),
];

#[async_trait]
impl EventConsumer for Usage {
    fn name(&self) -> &'static str {
        "billing.usage"
    }

    fn wants(&self, event_type: &str) -> bool {
        METERED.iter().any(|(t, ..)| *t == event_type)
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some((_, meter, field, source)) = METERED
            .iter()
            .find(|(t, ..)| *t == event.event_type.as_str())
        else {
            return Ok(());
        };
        let d = &event.data;
        let workspace = d
            .get("workspace_id")
            .and_then(Value::as_str)
            .and_then(|w| w.parse::<WorkspaceId>().ok());
        let (Some(workspace), Some(id)) = (workspace, d.get("id").and_then(Value::as_str)) else {
            return Ok(());
        };
        // Work on a team's own server is metered as that server's minutes (R123), never as
        // platform runner time as well.
        if d.get("runner")
            .and_then(Value::as_str)
            .is_some_and(|r| r.starts_with("byo:"))
        {
            return Ok(());
        }
        let quantity = d.get(*field).and_then(Value::as_i64).unwrap_or(0);
        // Serving events carry their own unique id; the others are named by their source.
        let id = if matches!(*source, "hosting" | "compute") {
            id.to_owned()
        } else {
            format!("{source}:{id}")
        };
        let detail = ["project_id", "runner"]
            .iter()
            .find_map(|k| d.get(*k).and_then(Value::as_str).map(str::to_owned));
        Recorder(self.0.clone())
            .record(UsageEvent {
                id,
                workspace,
                meter: *meter,
                quantity,
                at: event.ts,
                source: (*source).to_owned(),
                detail,
            })
            .await
    }
}

/// A deleted team: its usage is reported and its subscription cancelled now, with a final
/// invoice (R37). Prepaid credit stays in the ledger (refunds are a support matter).
struct TeamDeleted(Deps);

#[async_trait]
impl EventConsumer for TeamDeleted {
    fn name(&self) -> &'static str {
        "billing.team_deleted"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "team.deleted"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(workspace) = event
            .topic
            .split(':')
            .nth(1)
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let deps = &self.0;
        let account = deps.account(workspace).await?;
        if !live(account.status) {
            return Ok(());
        }
        let (Some(provider), Some(customer)) = (deps.provider_for(&account), &account.customer)
        else {
            return Ok(());
        };
        flush(deps, workspace).await?;
        report_all(deps, workspace).await?;
        close_now(deps, &account).await?;
        let snap = provider.cancel(customer, false).await?;
        let account = deps.account(workspace).await?;
        apply_snapshot(deps, &account, &snap).await
    }
}

// ── jobs ────────────────────────────────────────────────────────────────────

/// Reports unreported usage of paid accounts to the provider's meters (idempotent per usage id).
struct Report(Deps);

#[async_trait]
impl JobHandler for Report {
    fn kind(&self) -> &'static str {
        REPORT_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match report_due(&self.0, None).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// A report page's size.
const REPORT_PAGE: usize = 500;

/// Reports billable usage not yet reported (all teams, or one before it cancels), page after page
/// until the queue is drained or 50 s have passed. A row the provider refuses (a meter it has no
/// mapping for, among others) is set aside with the reason, since it can never succeed; an outage
/// stops the pass so the next run retries.
async fn report_due(deps: &Deps, workspace: Option<WorkspaceId>) -> Result<usize, OneError> {
    let started = std::time::Instant::now();
    let mut total = 0;
    loop {
        let (selected, done) = report_page(deps, workspace).await?;
        total += done;
        if selected < REPORT_PAGE || done == 0 || started.elapsed() >= Duration::from_secs(50) {
            return Ok(total);
        }
    }
}

/// One page of [`report_due`]: how many rows were read, and how many were settled.
async fn report_page(
    deps: &Deps,
    workspace: Option<WorkspaceId>,
) -> Result<(usize, usize), OneError> {
    let rows = sqlx::query(
        "SELECT u.id, u.meter, u.quantity, u.at, a.provider, a.customer_id
           FROM p_billing.usage u JOIN p_billing.accounts a ON a.workspace_id = u.workspace_id
          WHERE u.reported_at IS NULL AND u.billable AND a.customer_id IS NOT NULL
            AND ($1::text IS NULL OR u.workspace_id = $1)
          ORDER BY u.recorded_at LIMIT 500",
    )
    .bind(workspace.map(|w| w.to_string()))
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let selected = rows.len();
    let mut done = 0;
    for r in rows {
        let id: String = r.try_get("id").map_err(pg)?;
        let meter: String = r.try_get("meter").map_err(pg)?;
        let quantity: i64 = r.try_get("quantity").map_err(pg)?;
        let at: OffsetDateTime = r.try_get("at").map_err(pg)?;
        let provider_id: Option<String> = r.try_get("provider").map_err(pg)?;
        let customer: String = r.try_get("customer_id").map_err(pg)?;
        let Some(provider) = provider_id.and_then(|p| deps.providers.pick(Some(&p))) else {
            continue;
        };
        let refused = match provider
            .report_usage(&customer, &meter, quantity, &id, at)
            .await
        {
            Ok(()) => None,
            Err(e @ (OneError::Invalid(_) | OneError::NotFound(_))) => Some(e.to_string()),
            Err(e) => return Err(e),
        };
        if let Some(reason) = &refused {
            tracing::warn!(usage = %id, %reason, "billing: the provider refused a usage row");
        }
        sqlx::query(
            "UPDATE p_billing.usage SET reported_at = now(), report_error = $2 WHERE id = $1",
        )
        .bind(&id)
        .bind(&refused)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
        done += 1;
    }
    Ok((selected, done))
}

/// Closes ended periods: paid accounts re-read the provider's new period; the rest roll monthly.
struct Periods(Deps);

#[async_trait]
impl JobHandler for Periods {
    fn kind(&self) -> &'static str {
        PERIODS_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match close_ended(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

async fn close_ended(deps: &Deps) -> Result<usize, OneError> {
    let mut closed = 0;
    for account in store::ended(&deps.pool, 100).await? {
        // One team's failure (a provider error, a deleted customer) never holds up the others.
        match close_one(deps, &account).await {
            Ok(()) => closed += 1,
            Err(e) => {
                tracing::warn!(workspace = %account.workspace, error = %e, "billing: period not closed yet");
            }
        }
    }
    let _ = pass_credit(deps, None).await;
    Ok(closed)
}

async fn close_one(deps: &Deps, account: &Account) -> Result<(), OneError> {
    if account.customer.is_some()
        && live(account.status)
        && let Some(provider) = deps.provider_for(account)
    {
        // A provider outage leaves the period open; the next run tries again (R36).
        if converge(deps, &provider, account).await.is_ok() {
            let fresh = deps.account(account.workspace).await?;
            if fresh.period_end > OffsetDateTime::now_utc() - store::CLOSE_GRACE {
                return Ok(());
            }
        }
    }
    let mut current = deps.account(account.workspace).await?;
    // Usage dated before the boundary can still be in flight: close after a grace.
    let horizon = OffsetDateTime::now_utc() - store::CLOSE_GRACE;
    while current.period_end <= horizon {
        // Before each period closes: its builder and node time reach it, not a later one.
        flush(deps, current.workspace).await?;
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        store::close_period(
            &mut tx,
            &deps.entity,
            deps.catalogue(),
            &deps.settings.rates,
            &deps.settings.control_plane,
            &current,
            current.period_end,
        )
        .await?;
        let next_end = store::next_month(current.period_end);
        sqlx::query(
            "UPDATE p_billing.accounts SET period_start = $2, period_end = $3, updated_at = now()
              WHERE workspace_id = $1 AND period_start = $4",
        )
        .bind(current.workspace.to_string())
        .bind(current.period_end)
        .bind(next_end)
        .bind(current.period_start)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        tx.commit().await.map_err(pg)?;
        current = deps.account(current.workspace).await?;
    }
    notice(deps, current.workspace).await
}

/// Passes closed periods' credit to the provider (retries what an outage deferred).
struct PassCredit(Deps);

#[async_trait]
impl JobHandler for PassCredit {
    fn kind(&self) -> &'static str {
        PASS_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match pass_credit(&self.0, None).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

// ── routes ──────────────────────────────────────────────────────────────────

/// A plan as the page shows it: whether it is paid is said, never inferred from a price.
#[derive(Debug, Serialize)]
struct PlanView {
    #[serde(flatten)]
    plan: Plan,
    paid: bool,
}

impl From<Plan> for PlanView {
    fn from(plan: Plan) -> Self {
        Self {
            paid: plan.is_paid(),
            plan,
        }
    }
}

/// The team's builders (spec 013): how many members are builders, and what the plan allows
/// (advisory; `None` is unlimited).
#[derive(Debug, Serialize)]
struct BuildersView {
    count: i64,
    allowance: Option<i64>,
}

/// The time rates the page prints (it never hard-codes a price).
#[derive(Debug, Serialize)]
struct RatesView {
    /// The current plan's builder rate.
    builder_hour_micro_usd: i64,
    byo_server_month_minor: i64,
    node_month_minor: i64,
    hours_per_month: i64,
    cluster_minimum_minor: i64,
}

impl RatesView {
    fn of(plan: &Plan, settings: &Settings) -> Self {
        let cp = &settings.control_plane;
        Self {
            builder_hour_micro_usd: plan.builder_hour_micro_usd,
            byo_server_month_minor: plans::micro_to_minor(
                settings
                    .rates
                    .byo_server_minutes
                    .cost_micro(cp.hours_per_month.saturating_mul(60)),
            ),
            node_month_minor: cp.node_month_minor,
            hours_per_month: cp.hours_per_month,
            cluster_minimum_minor: cp.cluster_minimum_minor,
        }
    }
}

#[derive(Debug, Serialize)]
struct Overview {
    provider: Option<String>,
    plan: PlanView,
    subscribed_plan: String,
    status: &'static str,
    standing: Standing,
    reason: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    period_start: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    period_end: OffsetDateTime,
    cancel_at_period_end: bool,
    usage: Vec<Line>,
    spent_minor: i64,
    cap_minor: i64,
    credit_minor: i64,
    limit_minor: i64,
    percent: i64,
    alert: bool,
    plans: Vec<PlanView>,
    can_manage: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    synced_at: Option<OffsetDateTime>,
    builders: BuildersView,
    clusters: Vec<store::ClusterCharge>,
    /// `None` on an unlimited plan: no page names a price where nothing is charged.
    rates: Option<RatesView>,
}

async fn overview(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Overview>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:read").await?;
    let can_manage = Access::require(&deps.pool, &deps.tenancy, &p, "billing:manage")
        .await
        .is_ok();
    let v = view(&deps, a.workspace).await?;
    let provider = deps.provider_for(&v.account).map(|p| p.id().to_owned());
    let builders = BuildersView {
        count: deps.tenancy.builder_count(a.workspace).await?,
        allowance: v.plan.limits.get("builders").copied(),
    };
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let clusters = store::clusters(&mut conn, a.workspace, v.account.period_end).await?;
    drop(conn);
    let rates = (!v.plan.unlimited).then(|| RatesView::of(&v.plan, &deps.settings));
    Ok(Json(Overview {
        provider,
        reason: refusal(&v),
        subscribed_plan: v.account.plan.clone(),
        status: v.account.status.as_str(),
        standing: v.position.standing,
        period_start: v.account.period_start,
        period_end: v.account.period_end,
        cancel_at_period_end: v.account.cancel_at_period_end,
        usage: v.lines,
        spent_minor: v.position.spent_minor,
        cap_minor: v.account.cap_minor,
        credit_minor: v.credit_minor,
        limit_minor: v.position.limit_minor,
        percent: v.position.percent,
        alert: v.position.alert,
        plans: deps
            .catalogue()
            .iter()
            .cloned()
            .map(PlanView::from)
            .collect(),
        can_manage,
        synced_at: v.account.synced_at,
        plan: v.plan.into(),
        builders,
        clusters,
        rates,
    }))
}

#[derive(Debug, Deserialize)]
struct UsageQuery {
    limit: Option<i64>,
    /// Only rows before this RFC 3339 instant (the previous page's last `at`)…
    before: Option<String>,
    /// …and, at that same instant, before this id (the previous page's last `id`).
    before_id: Option<String>,
}

async fn usage(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<UsageQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:read").await?;
    let before = match q.before.as_deref() {
        Some(b) => Some(
            OffsetDateTime::parse(b, &time::format_description::well_known::Rfc3339)
                .map_err(|_| ApiError::invalid("`before` is an RFC 3339 instant"))?,
        ),
        None => None,
    };
    let rows = sqlx::query(
        "SELECT id, meter, quantity, at, source, detail FROM p_billing.usage
          WHERE workspace_id = $1
            AND ($2::timestamptz IS NULL OR (at, id) < ($2, COALESCE($4, '')))
          ORDER BY at DESC, id DESC LIMIT $3",
    )
    .bind(a.workspace.to_string())
    .bind(before)
    .bind(q.limit.unwrap_or(50).clamp(1, 200))
    .bind(q.before_id.as_deref())
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let at: OffsetDateTime = r.try_get("at").map_err(|e| ApiError::from(pg(e)))?;
        out.push(json!({
            "id": r.try_get::<String, _>("id").map_err(|e| ApiError::from(pg(e)))?,
            "meter": r.try_get::<String, _>("meter").map_err(|e| ApiError::from(pg(e)))?,
            "quantity": r.try_get::<i64, _>("quantity").map_err(|e| ApiError::from(pg(e)))?,
            "at": at.format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
            "source": r.try_get::<String, _>("source").map_err(|e| ApiError::from(pg(e)))?,
            "detail": r.try_get::<Option<String>, _>("detail").map_err(|e| ApiError::from(pg(e)))?,
        }));
    }
    Ok(Json(out))
}

async fn audit(deps: &Deps, a: &Access, action: &str, data: Value) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&a.principal, action)
            .in_workspace(a.workspace)
            .target(format!("billing:{}", a.workspace))
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

fn no_provider() -> OneError {
    OneError::NotConfigured("payments are not configured on this installation".into())
}

/// The provider customer for the workspace, created on first use.
async fn customer(
    deps: &Deps,
    a: &Access,
    provider: &Arc<dyn PaymentsProvider>,
    account: &Account,
) -> Result<String, OneError> {
    if account.provider.as_deref() == Some(provider.id())
        && let Some(c) = &account.customer
    {
        return Ok(c.clone());
    }
    let email: Option<String> = sqlx::query(
        "SELECT email FROM one_emails WHERE account_id = $1 ORDER BY is_primary DESC LIMIT 1",
    )
    .bind(a.account.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .map(|r| r.try_get("email"))
    .transpose()
    .map_err(pg)?;
    let name: String = sqlx::query("SELECT name FROM one_workspaces WHERE id = $1")
        .bind(a.workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?
        .map(|r| r.try_get("name"))
        .transpose()
        .map_err(pg)?
        .unwrap_or_default();
    let id = provider
        .ensure_customer(a.workspace, email.as_deref().unwrap_or_default(), &name)
        .await?;
    sqlx::query(
        "UPDATE p_billing.accounts SET provider = $2, customer_id = $3, updated_at = now()
          WHERE workspace_id = $1",
    )
    .bind(a.workspace.to_string())
    .bind(provider.id())
    .bind(&id)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(id)
}

fn return_url(deps: &Deps, outcome: &str) -> String {
    format!("{}/settings/billing?checkout={outcome}", deps.public)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanBody {
    plan: String,
}

async fn checkout(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<PlanBody>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:manage").await?;
    let Some(plan) = deps.catalogue().iter().find(|x| x.key == body.plan) else {
        return Err(ApiError::invalid(format!("unknown plan `{}`", body.plan)));
    };
    if !plan.is_paid() {
        return Err(ApiError::invalid(
            "to move to Hobby, cancel the subscription instead",
        ));
    }
    if !plan.self_serve {
        return Err(ApiError::invalid(format!(
            "{} is arranged with sales, not through a checkout",
            plan.name
        )));
    }
    let account = deps.account(a.workspace).await?;
    let provider = deps.provider_for(&account).ok_or_else(no_provider)?;
    let customer = customer(&deps, &a, &provider, &account).await?;
    audit(
        &deps,
        &a,
        "billing.plan_requested",
        json!({ "plan": plan.key }),
    )
    .await?;
    // Ask the provider, not our copy: a subscription whose webhook is late must be changed, never
    // doubled by a second checkout.
    let current = provider.subscription(&customer).await?;
    if live(current.status) {
        let account = deps.account(a.workspace).await?;
        apply_snapshot(&deps, &account, &current).await?;
        if current.plan == plan.key {
            return Err(ApiError::conflict(format!(
                "this team is already on {}",
                plan.name
            )));
        }
        let snap = provider.change_plan(&customer, &plan.key).await?;
        let account = deps.account(a.workspace).await?;
        apply_snapshot(&deps, &account, &snap).await?;
        return Ok(Json(json!({ "changed": true, "plan": snap.plan })));
    }
    let c = provider
        .checkout_plan(
            &customer,
            &plan.key,
            &return_url(&deps, "success"),
            &return_url(&deps, "cancelled"),
        )
        .await?;
    Ok(Json(json!({ "url": c.url, "id": c.id })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    #[serde(default = "yes")]
    at_period_end: bool,
}

const fn yes() -> bool {
    true
}

async fn cancel(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<CancelBody>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:manage").await?;
    let account = deps.account(a.workspace).await?;
    let (Some(provider), Some(customer)) = (deps.provider_for(&account), &account.customer) else {
        return Err(ApiError::conflict(
            "this team has no subscription to cancel",
        ));
    };
    // Everything metered so far — builder and node time included — reaches the provider before
    // the final invoice (R37), and an immediate cancel closes the period (passing its credit)
    // before the invoice is cut.
    flush(&deps, a.workspace).await?;
    report_all(&deps, a.workspace).await?;
    if !body.at_period_end {
        close_now(&deps, &account).await?;
    }
    let snap = provider.cancel(customer, body.at_period_end).await?;
    let account = deps.account(a.workspace).await?;
    apply_snapshot(&deps, &account, &snap).await?;
    audit(
        &deps,
        &a,
        "billing.cancelled",
        json!({ "at_period_end": body.at_period_end }),
    )
    .await?;
    Ok(Json(
        json!({ "status": snap.status.as_str(), "plan": snap.plan }),
    ))
}

async fn portal(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:manage").await?;
    let account = deps.account(a.workspace).await?;
    let provider = deps.provider_for(&account).ok_or_else(no_provider)?;
    let customer = customer(&deps, &a, &provider, &account).await?;
    let url = provider
        .portal_url(&customer, &return_url(&deps, "portal"))
        .await?;
    Ok(Json(json!({ "url": url })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapBody {
    cap_minor: i64,
}

async fn set_cap(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<CapBody>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:manage").await?;
    if !(0..=100_000_000).contains(&body.cap_minor) {
        return Err(ApiError::invalid("the cap is between $0 and $1,000,000"));
    }
    let before = deps.account(a.workspace).await?;
    // A raised cap re-arms this period's alert and pause notices against the new limit.
    sqlx::query(
        "UPDATE p_billing.accounts
            SET spend_cap_minor = $2, updated_at = now(),
                alerted_period = CASE WHEN $2 > spend_cap_minor THEN NULL ELSE alerted_period END,
                paused_period = CASE WHEN $2 > spend_cap_minor THEN NULL ELSE paused_period END
          WHERE workspace_id = $1",
    )
    .bind(a.workspace.to_string())
    .bind(body.cap_minor)
    .execute(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    audit(
        &deps,
        &a,
        "billing.cap_changed",
        json!({ "from_minor": before.cap_minor, "to_minor": body.cap_minor }),
    )
    .await?;
    notice(&deps, a.workspace).await?;
    Ok(Json(json!({ "cap_minor": body.cap_minor })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TopUpBody {
    amount_minor: i64,
}

async fn top_up(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<TopUpBody>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:manage").await?;
    let (min, max) = (
        deps.settings.top_up_min_minor,
        deps.settings.top_up_max_minor,
    );
    if !(min..=max).contains(&body.amount_minor) {
        return Err(ApiError::invalid(format!(
            "a top-up is between {} and {}",
            dollars(min),
            dollars(max)
        )));
    }
    let account = deps.account(a.workspace).await?;
    let provider = deps.provider_for(&account).ok_or_else(no_provider)?;
    let customer = customer(&deps, &a, &provider, &account).await?;
    let c = provider
        .checkout_top_up(
            &customer,
            Money::from_minor(body.amount_minor, Currency::Usd),
            &return_url(&deps, "success"),
            &return_url(&deps, "cancelled"),
        )
        .await?;
    audit(
        &deps,
        &a,
        "billing.top_up_requested",
        json!({ "amount_minor": body.amount_minor }),
    )
    .await?;
    Ok(Json(json!({ "url": c.url, "id": c.id })))
}

async fn sync(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "billing:manage").await?;
    let account = deps.account(a.workspace).await?;
    if let Some(provider) = deps.provider_for(&account) {
        converge(&deps, &provider, &account).await?;
    }
    Ok(Json(json!({ "synced": true })))
}

/// A provider's webhook (R140: never behind the billing gate). Bad signature → 400; nothing to
/// verify with → 200 (acknowledged, ignored); a failure while acting → 500 so it is retried.
async fn hook(
    State(deps): State<Deps>,
    Path(provider_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    receive(&deps, &provider_id, &headers, &body).await
}

async fn stripe_alias(
    State(deps): State<Deps>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    receive(&deps, "stripe", &headers, &body).await
}

async fn receive(
    deps: &Deps,
    provider_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> (StatusCode, Json<Value>) {
    let Some(provider) = deps.providers.pick(Some(provider_id)) else {
        return (
            StatusCode::OK,
            Json(json!({ "ignored": "no such provider" })),
        );
    };
    let map: BTreeMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_ascii_lowercase(), v.to_str().ok()?.to_owned())))
        .collect();
    let event = match provider.verify_webhook(&map, body, OffsetDateTime::now_utc()) {
        Ok(e) => e,
        Err(OneError::NotConfigured(_)) => {
            // Retried by the provider once the secret is configured, instead of lost.
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "webhook verification is not configured" })),
            );
        }
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };
    let ProviderEvent::Hint { id, customer, kind } = event else {
        return (StatusCode::OK, Json(json!({ "ignored": "not acted on" })));
    };
    match handle_hint(deps, &provider, &id, &customer, &kind).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "received": id }))),
        Err(e) => {
            tracing::warn!(provider = provider_id, error = %e, "payment webhook failed; the provider will retry");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "not processed; retry" })),
            )
        }
    }
}

// ── the plugin ──────────────────────────────────────────────────────────────

/// The plugin.
#[derive(Default)]
pub struct BillingPlugin {
    deps: OnceLock<Deps>,
}

impl BillingPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for BillingPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Invoice addresses, the staff credit history (audit) and the money ledger (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::Directory,
            ever_one_plugin_api::CoreAccess::AuditRead,
            ever_one_plugin_api::CoreAccess::Ledger,
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_billing",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let settings = settings(cx.config())?;
        let sold = settings
            .plans
            .clone()
            .unwrap_or_else(plans::default_catalogue);
        let entity = PlatformEntity::new(settings.platform_entity.clone())
            .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            providers: r.require::<PaymentsProviders>(MANIFEST.id)?,
            settings: Arc::new(settings),
            sold: Arc::new(sold),
            open: Arc::new(plans::open_catalogue()),
            entity,
            public: r
                .get::<PublicUrl>()
                .map_or_else(String::new, |u| u.0.trim_end_matches('/').to_owned()),
            staff: r.get::<ever_one_staff_api::Staff>().unwrap_or_default(),
        };
        let gate = Arc::new(Gate(deps.clone()));
        r.require::<Metering>(MANIFEST.id)?
            .install(Arc::new(Recorder(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        r.require::<BillingGates>(MANIFEST.id)?
            .install(gate.clone())
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        r.require::<DeployGates>(MANIFEST.id)?
            .install(gate)
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let _ = self.deps.set(deps);
        Ok(())
    }

    /// Says at boot which rule holds, now that every provider has registered.
    async fn started(&self, _cx: &PluginContext) -> PluginResult<()> {
        let Some(deps) = self.deps.get() else {
            return Ok(());
        };
        let named = deps.settings.provider.as_deref();
        let missing = named.filter(|id| deps.providers.pick(Some(id)).is_none());
        if let Some(id) = missing {
            tracing::warn!(
                provider = id,
                "billing: the named payment provider is not configured; plan limits still apply"
            );
        }
        if deps.catalogue().iter().any(|p| p.unlimited) {
            tracing::info!("billing: no payment provider, so no plan limits");
        }
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/settings/billing")?])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(Hints(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(Usage(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(TeamDeleted(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(control_plane::ControlPlane(d.clone())) as Arc<dyn EventConsumer>,
                ]
            })
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(Report(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(Periods(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(PassCredit(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(builders::Roll(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(control_plane::Settle(d.clone())) as Arc<dyn JobHandler>,
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![
            Schedule {
                kind: REPORT_JOB,
                every: Duration::from_secs(60),
                payload: json!({}),
            },
            Schedule {
                kind: PERIODS_JOB,
                every: Duration::from_secs(300),
                payload: json!({}),
            },
            Schedule {
                kind: PASS_JOB,
                every: Duration::from_secs(300),
                payload: json!({}),
            },
            Schedule {
                kind: builders::ROLL_JOB,
                every: Duration::from_secs(60),
                payload: json!({}),
            },
            Schedule {
                kind: control_plane::SETTLE_JOB,
                every: Duration::from_secs(60),
                payload: json!({}),
            },
        ]
    }
}

impl HttpSurface for BillingPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(overview))
            .route("/usage", get(usage))
            .route("/checkout", post(checkout))
            .route("/cancel", post(cancel))
            .route("/portal", post(portal))
            .route("/cap", put(set_cap))
            .route("/top-up", post(top_up))
            .route("/sync", post(sync))
            .route("/activity", post(builders::activity))
            .with_state(deps.clone())
            .merge(staff::router(deps))
    }

    fn root_router(&self) -> Option<Router> {
        let deps = self.deps.get().cloned()?;
        Some(
            Router::new()
                .route("/v1/hooks/payments/{provider}", post(hook))
                .route("/api/webhooks/stripe", post(stripe_alias))
                .with_state(deps),
        )
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "billing:",
            access: TopicAccess::Workspace {
                permission: "billing:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("billing.updated", &["standing", "plan", "status"]),
            ("billing.cap_alert", &["percent"]),
            ("billing.paused", &["reason"]),
        ]
    }
}

#[cfg(test)]
mod tests {
    use ever_one_billing_api::{GatedWork, Meter, Standing, UsageEvent};
    use ever_one_core::WorkspaceId;
    use ever_one_payments_api::SubscriptionStatus;
    use serde_json::json;
    use time::{Duration, OffsetDateTime};

    use crate::plans::{self, Plan};
    use crate::store::Account;

    /// An hour of runner time, in seconds.
    const HOUR: i64 = 3_600;

    /// A team without prepaid credit, on `catalogue`, after `used`.
    fn team(
        catalogue: &[Plan],
        plan: &str,
        status: SubscriptionStatus,
        used: &[(Meter, i64)],
    ) -> super::View {
        let now = OffsetDateTime::now_utc();
        let account = Account {
            workspace: WorkspaceId::new(),
            provider: None,
            customer: None,
            plan: plan.into(),
            status,
            period_start: now,
            period_end: now + Duration::days(30),
            cancel_at_period_end: false,
            cap_minor: 10_000,
            synced_at: None,
        };
        let used = used.iter().copied().collect();
        super::derive(account, &used, 0, catalogue, &super::Settings::default())
    }

    fn may(v: &super::View, work: GatedWork) -> bool {
        super::allowed(v, work).is_ok()
    }

    /// Everything a plan can refuse.
    const GATED: [GatedWork; 8] = [
        GatedWork::ConsoleStart,
        GatedWork::TaskStart,
        GatedWork::AiCall,
        GatedWork::ByoMeter,
        GatedWork::ByoCloud,
        GatedWork::ManagedServer,
        GatedWork::Sso,
        GatedWork::ByoKubernetes,
    ];

    #[test]
    fn plan_limits_need_a_provider_or_the_operators_own_terms() {
        let apply = |config: serde_json::Value, provider_registered: bool| {
            super::settings(&config)
                .unwrap()
                .plans_apply(provider_registered)
        };
        assert!(
            !apply(serde_json::Value::Null, false),
            "a fresh installation"
        );
        assert!(apply(serde_json::Value::Null, true), "a provider");
        assert!(
            apply(json!({ "provider": "stripe" }), false),
            "a named provider whose key is missing"
        );
        let hobby = json!({ "key": "hobby", "name": "Hobby", "price_minor": 0 });
        assert!(apply(json!({ "plans": [hobby] }), false), "own plans");
        assert!(
            apply(json!({ "rates": { "runner_seconds": 100 } }), false),
            "own rates"
        );
        assert!(
            apply(
                json!({ "control_plane": { "node_month_minor": 500 } }),
                false
            ),
            "own cluster prices"
        );
        assert!(
            !apply(json!({ "alert_percent": 80 }), false),
            "a setting that sells nothing"
        );
    }

    #[test]
    fn nothing_is_refused_or_paused_where_nothing_is_sold() {
        let open = plans::open_catalogue();
        let used: Vec<_> = Meter::ALL.iter().map(|m| (*m, 1_000 * HOUR)).collect();
        // Whatever an earlier provider left on the account.
        for (plan, status) in [
            (plans::HOBBY, SubscriptionStatus::None),
            ("pro", SubscriptionStatus::Canceled),
            ("enterprise", SubscriptionStatus::Paused),
        ] {
            let v = team(&open, plan, status, &used);
            for work in GATED {
                assert!(may(&v, work), "{work:?} on {plan}, {status:?}");
            }
            assert_eq!(v.position.standing, Standing::Active, "{plan}, {status:?}");
            assert_eq!(v.position.spent_minor, 0);
            assert_eq!(super::refusal(&v), None);
        }
    }

    /// The example of `docs/self-hosting.md`.
    #[test]
    fn an_operator_sets_own_limits_without_a_provider() {
        let settings = super::settings(&json!({ "plans": [{
            "key": "hobby", "name": "Team", "price_minor": 0,
            "included": { "runner_seconds": 36_000 }, "features": ["byo_servers"],
        }] }))
        .unwrap();
        assert!(settings.plans_apply(false));
        let own = settings.plans.unwrap();
        let after = |hours: i64| {
            let used = [(Meter::RunnerSeconds, hours * HOUR)];
            team(&own, plans::HOBBY, SubscriptionStatus::None, &used)
        };
        assert!(may(&after(0), GatedWork::ByoMeter));
        assert!(!may(&after(0), GatedWork::Sso));
        assert!(may(&after(10), GatedWork::TaskStart));
        assert!(!may(&after(11), GatedWork::TaskStart));
    }

    #[test]
    fn a_live_subscription_keeps_its_plan_without_a_provider() {
        let open = plans::open_catalogue();
        let pro = |used: &[(Meter, i64)]| team(&open, "pro", SubscriptionStatus::Active, used);
        assert!(may(&pro(&[]), GatedWork::ByoMeter));
        assert!(!may(&pro(&[]), GatedWork::Sso));
        let spent = pro(&[(Meter::ByoServerMinutes, 1_460_000)]);
        assert_eq!(spent.position.standing, Standing::PausedByCap, "its cap");
    }

    #[test]
    fn hobby_has_its_limits() {
        let sold = plans::default_catalogue();
        let hobby =
            |used: &[(Meter, i64)]| team(&sold, plans::HOBBY, SubscriptionStatus::None, used);
        for work in [
            GatedWork::ByoMeter,
            GatedWork::ByoCloud,
            GatedWork::ByoKubernetes,
            GatedWork::Sso,
            GatedWork::ManagedServer,
        ] {
            assert!(!may(&hobby(&[]), work), "{work:?} comes with a paid plan");
        }
        let within = hobby(&[(Meter::RunnerSeconds, HOUR)]);
        assert!(may(&within, GatedWork::TaskStart));
        let past = hobby(&[(Meter::RunnerSeconds, HOUR + 1)]);
        assert!(!may(&past, GatedWork::TaskStart), "the hour is used up");
        assert!(!may(&past, GatedWork::ConsoleStart));
        let asked = hobby(&[(Meter::AiCostMicroUsd, 500_000)]);
        assert!(!may(&asked, GatedWork::AiCall), "the model cost is used up");
    }

    #[test]
    fn settings_refuse_a_catalogue_without_hobby() {
        assert!(super::settings(&serde_json::Value::Null).is_ok());
        assert!(super::settings(&json!({ "plans": [] })).is_err());
        assert!(super::settings(&json!({ "alert_percent": 0 })).is_err());
        assert!(super::settings(&json!({ "platform_entity": "Not Valid" })).is_err());
        assert!(super::settings(&json!({ "rates": { "runner_seconds": 100 } })).is_ok());
    }

    #[test]
    fn settings_refuse_markups_flat_prices_and_bad_rates() {
        let refused = |config: serde_json::Value| super::settings(&config).is_err();
        assert!(
            refused(json!({ "rates": { "ai_cost_micro_usd": 2 } })),
            "an AI markup"
        );
        assert!(!refused(json!({ "rates": { "ai_cost_micro_usd": 1 } })));
        let hobby = json!({ "key": "hobby", "name": "Hobby", "price_minor": 0 });
        assert!(
            refused(json!({ "plans": [hobby,
                { "key": "pro", "name": "Pro", "price_minor": 2000, "self_serve": true }] })),
            "a flat plan price"
        );
        assert!(!refused(json!({ "plans": [hobby,
            { "key": "pro", "name": "Pro", "price_minor": 0, "builder_hour_micro_usd": 100_000 },
            { "key": "enterprise", "name": "Enterprise", "price_minor": null }] })));
        assert!(
            refused(json!({ "plans": [hobby,
                { "key": "pro", "name": "Pro", "price_minor": 0, "builder_hour_micro_usd": -1 }] })),
            "a negative builder rate"
        );
        assert!(
            refused(json!({ "top_up_fee_percent": 3 })),
            "no top-up fee field"
        );
        assert!(
            refused(json!({ "rates": { "ai_markup_percent": 10 } })),
            "no markup field"
        );
        assert!(
            refused(
                json!({ "rates": { "byo_server_minutes": { "micro_usd": 3_000_000, "per": 0 } } })
            ),
            "a ratio per nothing"
        );
        assert!(refused(json!({ "rates": { "runner_seconds": -1 } })));
        assert!(refused(
            json!({ "control_plane": { "hours_per_month": 0 } })
        ));
        assert!(refused(
            json!({ "control_plane": { "cluster_minimum_minor": -1 } })
        ));
        assert!(!refused(
            json!({ "rates": { "byo_server_minutes": { "micro_usd": 3_000_000, "per": 43_800 } } })
        ));
    }

    #[test]
    fn published_rates_match_labs_320() {
        let s = super::settings(&serde_json::Value::Null).unwrap();
        let catalogue = plans::default_catalogue();
        let pro = &catalogue[1];
        let rates = super::RatesView::of(pro, &s);
        assert_eq!(
            rates.builder_hour_micro_usd, 100_000,
            "$0.10 per active builder hour"
        );
        assert_eq!(
            rates.byo_server_month_minor, 300,
            "$3 per BYO server per month"
        );
        assert_eq!(rates.node_month_minor, 300, "$3 per node per month");
        assert_eq!(rates.hours_per_month, 730);
        assert_eq!(
            rates.cluster_minimum_minor, 1_000,
            "$10 per cluster per month"
        );
        assert_eq!(s.default_cap_minor, 10_000, "a $100 spend cap");
        assert_eq!(s.alert_percent, 75);
        assert_eq!(
            super::RatesView::of(&catalogue[0], &s).builder_hour_micro_usd,
            0,
            "builder time is free on Hobby"
        );
    }

    #[test]
    fn producers_cannot_record_derived_meters() {
        let ws = WorkspaceId::new();
        for meter in Meter::ALL {
            let event = UsageEvent::now(ws, meter, 60, "test", "x");
            let derived = matches!(meter, Meter::BuilderSeconds | Meter::ControlPlaneCents);
            assert_eq!(
                super::producer_may_record(&event).is_err(),
                derived,
                "{}",
                meter.as_str()
            );
        }
    }
}
