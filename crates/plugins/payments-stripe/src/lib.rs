//! `payments-stripe` — Stripe as the payment provider (spec 004; rules R31–R36, R122–R125,
//! R140, R144).
//!
//! Registers only when a secret key is configured (`STRIPE_SECRET_KEY` by default; test keys
//! `sk_test_…` run Stripe's test mode). Talks to the REST API directly: customers, hosted
//! Checkout for plans and top-ups, subscription changes, the billing portal, **meter events** for
//! usage (idempotent on billing's usage id), and the **customer balance** for prepaid credit
//! (R125: Stripe is the record and applies it to invoices).
//!
//! Spec 001 D18 (spec 013): no plan has a flat price. A plan's Stripe Price is the **metered
//! builder-time Price** (`ever_builder_seconds`), so a plan checkout sends no quantity; the
//! control plane's metered Price (`ever_control_plane_cents`) rides along on every plan checkout.
//! The builder Price is never also listed as a metered Price: two items on one meter bill twice.
//! Top-ups are charged at face value, with no fee.
//!
//! Webhooks land on billing's routes (`/v1/hooks/payments/stripe`, `/api/webhooks/stripe`); this
//! plugin only verifies them ([`webhook::verify_signature`]) and names what they are about.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

pub mod webhook;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Money, OneError, WorkspaceId};
use ever_one_payments_api::{
    Checkout, PaymentsProvider, PaymentsProviders, ProviderEvent, SubscriptionSnapshot,
    SubscriptionStatus,
};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("payments-stripe"),
    name: "Stripe",
    version: "0.1.0",
    description: "Stripe subscriptions, Checkout, meter events and customer credit.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &["api.stripe.com"],
    env: &[
        "STRIPE_SECRET_KEY",
        "STRIPE_WEBHOOK_SECRET",
        "STRIPE_PRICE_PRO",
        "STRIPE_PRICE_ENTERPRISE",
        "STRIPE_PRICE_METER_CONTROL_PLANE",
    ],
    storage: &[],
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The environment variable holding the secret key.
    secret_key_env: String,
    /// The environment variable holding the webhook signing secret.
    webhook_secret_env: String,
    /// The API base (a test double in tests).
    api_base: String,
    /// Plan key → env var holding its metered builder-time Price (spec 001 D18: no flat plan
    /// price).
    prices: BTreeMap<String, String>,
    /// Environment variables holding metered Price ids added to every plan checkout (the control
    /// plane's by default). Never a plan's Price: two items on one meter bill twice.
    metered_prices: Vec<String>,
    /// Billing meter → Stripe meter `event_name`, merged over the defaults. A meter without one is
    /// refused (billing sets its rows aside), never silently skipped.
    meter_events: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        let pairs = |p: &[(&str, &str)]| {
            p.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        Self {
            secret_key_env: "STRIPE_SECRET_KEY".into(),
            webhook_secret_env: "STRIPE_WEBHOOK_SECRET".into(),
            api_base: "https://api.stripe.com".into(),
            prices: pairs(&[
                ("pro", "STRIPE_PRICE_PRO"),
                ("enterprise", "STRIPE_PRICE_ENTERPRISE"),
            ]),
            metered_prices: vec!["STRIPE_PRICE_METER_CONTROL_PLANE".into()],
            // Ever One's own event names (`builder_active_seconds`, `control_plane_fee_cents`),
            // distinct from any other product's, so a shared Stripe account never counts anyone
            // twice.
            meter_events: pairs(&[
                ("runner_seconds", "ever_runner_seconds"),
                ("hosting_minutes", "ever_hosting_minutes"),
                ("node_minutes", "ever_node_minutes"),
                ("byo_server_minutes", "ever_byo_server_minutes"),
                ("ai_cost_micro_usd", "ever_ai_cost_micro_usd"),
                ("builder_seconds", "ever_builder_seconds"),
                ("control_plane_cents", "ever_control_plane_cents"),
            ]),
        }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    let mut s: Settings =
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?;
    // An operator's map remaps or adds meters; it never drops the defaults. The same for metered
    // Prices: a list that left out the control plane's would have its usage accepted by Stripe and
    // never invoiced.
    let mut events = Settings::default().meter_events;
    events.append(&mut s.meter_events);
    s.meter_events = events;
    let mut metered = Settings::default().metered_prices;
    for var in std::mem::take(&mut s.metered_prices) {
        if !metered.contains(&var) {
            metered.push(var);
        }
    }
    s.metered_prices = metered;
    Ok(s)
}

/// Metered Price variables that are also a plan's Price variable: listing one bills its meter
/// twice (spec 013), so they are refused at start.
fn doubled_prices(s: &Settings) -> Vec<String> {
    s.metered_prices
        .iter()
        .filter(|v| s.prices.values().any(|p| p == *v))
        .cloned()
        .collect()
}

/// A plan's hosted checkout: its metered builder-time Price and every other metered Price, with
/// no quantity (Stripe refuses one on a metered line; spec 001 D18: no flat plan price).
fn plan_checkout_form(
    customer: &str,
    plan: &str,
    price: &str,
    metered: &[String],
    success_url: &str,
    cancel_url: &str,
) -> Form {
    let mut body = form(&[
        ("mode", "subscription"),
        ("customer", customer),
        ("success_url", success_url),
        ("cancel_url", cancel_url),
        ("line_items[0][price]", price),
        ("metadata[plan]", plan),
        ("subscription_data[metadata][plan]", plan),
    ]);
    for (i, metered) in metered.iter().enumerate() {
        body.push((format!("line_items[{}][price]", i + 1), metered.clone()));
    }
    body
}

/// A top-up's hosted checkout: one line at face value (R125: no fee).
///
/// Stripe invoices a subscription on its own, but a one-off payment gets an invoice only when the
/// session asks for one, so a top-up sends `invoice_creation` (payment mode only: Stripe refuses
/// it on a subscription session). The seller's tax ID and footer come from the account's invoice
/// settings, not from here. The `invoice.paid` this adds routes as a subscription hint, which only
/// re-reads the customer's subscription; the credit is still posted from the checkout session.
fn top_up_form(customer: &str, amount_minor: i64, success_url: &str, cancel_url: &str) -> Form {
    let cents = amount_minor.to_string();
    form(&[
        ("mode", "payment"),
        ("customer", customer),
        ("success_url", success_url),
        ("cancel_url", cancel_url),
        ("line_items[0][quantity]", "1"),
        ("line_items[0][price_data][currency]", "usd"),
        ("line_items[0][price_data][unit_amount]", cents.as_str()),
        (
            "line_items[0][price_data][product_data][name]",
            "Ever credit",
        ),
        ("metadata[kind]", "top_up"),
        ("invoice_creation[enabled]", "true"),
        ("invoice_creation[invoice_data][metadata][kind]", "top_up"),
    ])
}

fn env(name: &str) -> Option<String> {
    ever_one_plugin_api::env::operator_named(&crate::MANIFEST, name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

fn upstream(message: impl Into<String>) -> OneError {
    OneError::Upstream {
        service: "stripe".into(),
        message: message.into(),
    }
}

/// The Stripe client and provider.
pub struct Stripe {
    http: reqwest::Client,
    base: String,
    key: String,
    webhook_secret: Option<String>,
    /// plan → price id
    prices: BTreeMap<String, String>,
    metered: Vec<String>,
    events: BTreeMap<String, String>,
}

type Form = Vec<(String, String)>;

fn form(pairs: &[(&str, &str)]) -> Form {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

impl Stripe {
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, OneError> {
        let response = request
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(body);
        }
        let message = body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("request failed")
            .to_owned();
        Err(match status.as_u16() {
            400 | 402 => OneError::invalid(format!("Stripe: {message}")),
            404 => OneError::not_found(format!("Stripe: {message}")),
            429 => OneError::TooMany(format!("Stripe: {message}")),
            _ => upstream(format!("{status}: {message}")),
        })
    }

    async fn post(
        &self,
        path: &str,
        body: &Form,
        idempotency: Option<&str>,
    ) -> Result<Value, OneError> {
        let mut request = self.http.post(format!("{}{path}", self.base)).form(body);
        if let Some(key) = idempotency {
            request = request.header("Idempotency-Key", key);
        }
        self.send(request).await
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, OneError> {
        self.send(self.http.get(format!("{}{path}", self.base)).query(query))
            .await
    }

    fn price(&self, plan: &str) -> Result<&str, OneError> {
        self.prices.get(plan).map(String::as_str).ok_or_else(|| {
            OneError::invalid(format!("the `{plan}` plan has no Stripe price configured"))
        })
    }

    fn plan_of(&self, sub: &Value) -> String {
        if let Some(plan) = sub
            .get("metadata")
            .and_then(|m| m.get("plan"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            return plan.to_owned();
        }
        let sub_items = items(sub);
        let item_prices: Vec<&str> = sub_items
            .iter()
            .filter_map(|i| {
                i.get("price")
                    .and_then(|p| p.get("id"))
                    .and_then(Value::as_str)
            })
            .collect();
        self.prices
            .iter()
            .find(|(_, price)| item_prices.contains(&price.as_str()))
            .map_or_else(|| "pro".to_owned(), |(plan, _)| plan.clone())
    }

    fn snapshot_of(&self, sub: &Value) -> SubscriptionSnapshot {
        let status = sub.get("status").and_then(Value::as_str).unwrap_or("");
        let at = |key: &str| {
            sub.get(key)
                .and_then(Value::as_i64)
                // Newer API versions moved the period onto the subscription items.
                .or_else(|| {
                    items(sub)
                        .first()
                        .and_then(|i| i.get(key))
                        .and_then(Value::as_i64)
                })
                .and_then(|t| OffsetDateTime::from_unix_timestamp(t).ok())
        };
        SubscriptionSnapshot {
            id: sub.get("id").and_then(Value::as_str).map(str::to_owned),
            plan: self.plan_of(sub),
            status: map_status(status),
            current_period_start: at("current_period_start"),
            current_period_end: at("current_period_end"),
            cancel_at_period_end: sub
                .get("cancel_at_period_end")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    /// The customer's subscriptions, newest first.
    async fn subscriptions(&self, customer: &str) -> Result<Vec<Value>, OneError> {
        let list = self
            .get(
                "/v1/subscriptions",
                &[("customer", customer), ("status", "all"), ("limit", "5")],
            )
            .await?;
        Ok(list
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    async fn live_subscription(&self, customer: &str) -> Result<Option<Value>, OneError> {
        Ok(self.subscriptions(customer).await?.into_iter().find(|s| {
            matches!(
                map_status(s.get("status").and_then(Value::as_str).unwrap_or("")),
                SubscriptionStatus::Active
                    | SubscriptionStatus::Trialing
                    | SubscriptionStatus::PastDue
                    | SubscriptionStatus::Paused
            )
        }))
    }
}

fn items(sub: &Value) -> Vec<Value> {
    sub.get("items")
        .and_then(|i| i.get("data"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Stripe's statuses on ours (`unpaid` keeps access as past due, R35).
#[must_use]
pub fn map_status(status: &str) -> SubscriptionStatus {
    match status {
        "active" => SubscriptionStatus::Active,
        "trialing" => SubscriptionStatus::Trialing,
        "past_due" | "unpaid" => SubscriptionStatus::PastDue,
        "canceled" | "incomplete_expired" => SubscriptionStatus::Canceled,
        "paused" => SubscriptionStatus::Paused,
        _ => SubscriptionStatus::None,
    }
}

#[async_trait]
impl PaymentsProvider for Stripe {
    fn id(&self) -> &'static str {
        "stripe"
    }

    async fn ensure_customer(
        &self,
        workspace: WorkspaceId,
        email: &str,
        name: &str,
    ) -> Result<String, OneError> {
        let ws = workspace.to_string();
        let mut body = form(&[("metadata[workspace_id]", ws.as_str())]);
        if !email.is_empty() {
            body.push(("email".into(), email.into()));
        }
        if !name.is_empty() {
            body.push(("name".into(), name.into()));
        }
        let customer = self
            .post("/v1/customers", &body, Some(&format!("customer:{ws}")))
            .await?;
        customer
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| upstream("a customer without an id"))
    }

    async fn checkout_plan(
        &self,
        customer: &str,
        plan: &str,
        success_url: &str,
        cancel_url: &str,
    ) -> Result<Checkout, OneError> {
        let price = self.price(plan)?;
        let body = plan_checkout_form(
            customer,
            plan,
            price,
            &self.metered,
            success_url,
            cancel_url,
        );
        let session = self.post("/v1/checkout/sessions", &body, None).await?;
        checkout_of(&session)
    }

    async fn change_plan(
        &self,
        customer: &str,
        plan: &str,
    ) -> Result<SubscriptionSnapshot, OneError> {
        let price = self.price(plan)?;
        let sub = self
            .live_subscription(customer)
            .await?
            .ok_or_else(|| OneError::conflict("no live subscription to change"))?;
        let id = sub.get("id").and_then(Value::as_str).unwrap_or_default();
        // The plan item (the builder-time Price) is the one priced by a plan; the other metered
        // items stay as they are.
        let plan_prices: Vec<&str> = self.prices.values().map(String::as_str).collect();
        let item = items(&sub)
            .into_iter()
            .find(|i| {
                i.get("price")
                    .and_then(|p| p.get("id"))
                    .and_then(Value::as_str)
                    .is_some_and(|p| plan_prices.contains(&p))
            })
            .and_then(|i| i.get("id").and_then(Value::as_str).map(str::to_owned))
            .ok_or_else(|| upstream("the subscription has no plan item"))?;
        let updated = self
            .post(
                &format!("/v1/subscriptions/{id}"),
                &form(&[
                    ("items[0][id]", item.as_str()),
                    ("items[0][price]", price),
                    ("proration_behavior", "create_prorations"),
                    ("cancel_at_period_end", "false"),
                    ("metadata[plan]", plan),
                ]),
                None,
            )
            .await?;
        Ok(self.snapshot_of(&updated))
    }

    async fn cancel(
        &self,
        customer: &str,
        at_period_end: bool,
    ) -> Result<SubscriptionSnapshot, OneError> {
        let Some(sub) = self.live_subscription(customer).await? else {
            return self.subscription(customer).await;
        };
        let id = sub.get("id").and_then(Value::as_str).unwrap_or_default();
        let updated = if at_period_end {
            self.post(
                &format!("/v1/subscriptions/{id}"),
                &form(&[("cancel_at_period_end", "true")]),
                None,
            )
            .await?
        } else {
            // The final invoice now, with the period's metered usage and prorations (R37).
            self.send(
                self.http
                    .delete(format!("{}/v1/subscriptions/{id}", self.base))
                    .query(&[("invoice_now", "true"), ("prorate", "true")]),
            )
            .await?
        };
        Ok(self.snapshot_of(&updated))
    }

    async fn portal_url(&self, customer: &str, return_url: &str) -> Result<String, OneError> {
        let session = self
            .post(
                "/v1/billing_portal/sessions",
                &form(&[("customer", customer), ("return_url", return_url)]),
                None,
            )
            .await?;
        session
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| upstream("a portal session without a url"))
    }

    async fn checkout_top_up(
        &self,
        customer: &str,
        amount: Money,
        success_url: &str,
        cancel_url: &str,
    ) -> Result<Checkout, OneError> {
        let session = self
            .post(
                "/v1/checkout/sessions",
                &top_up_form(customer, amount.minor(), success_url, cancel_url),
                None,
            )
            .await?;
        checkout_of(&session)
    }

    async fn report_usage(
        &self,
        customer: &str,
        meter: &str,
        quantity: i64,
        identifier: &str,
        at: OffsetDateTime,
    ) -> Result<(), OneError> {
        // Refused, not skipped: billing sets the row aside with the reason, so an unmapped meter
        // is visible instead of silently unbilled.
        let Some(event) = self.events.get(meter) else {
            return Err(OneError::invalid(format!("no Stripe meter for `{meter}`")));
        };
        let value = quantity.to_string();
        let timestamp = at.unix_timestamp().to_string();
        match self
            .post(
                "/v1/billing/meter_events",
                &form(&[
                    ("event_name", event.as_str()),
                    ("payload[stripe_customer_id]", customer),
                    ("payload[value]", value.as_str()),
                    ("identifier", identifier),
                    ("timestamp", timestamp.as_str()),
                ]),
                Some(&format!("meter:{identifier}")),
            )
            .await
        {
            // Stripe refuses a repeated identifier: it was reported already.
            Err(OneError::Invalid(m)) if m.contains("identifier") => Ok(()),
            other => other.map(|_| ()),
        }
    }

    async fn grant_credit(
        &self,
        customer: &str,
        amount: Money,
        reference: &str,
    ) -> Result<(), OneError> {
        // A negative balance transaction is credit Stripe applies to the next invoices.
        let credit = (-amount.minor()).to_string();
        self.post(
            &format!("/v1/customers/{customer}/balance_transactions"),
            &form(&[
                ("amount", credit.as_str()),
                ("currency", "usd"),
                ("description", "Ever credit top-up"),
                ("metadata[reference]", reference),
            ]),
            Some(&format!("credit:{reference}")),
        )
        .await?;
        Ok(())
    }

    async fn credit_balance(&self, customer: &str) -> Result<Option<Money>, OneError> {
        let c = self.get(&format!("/v1/customers/{customer}"), &[]).await?;
        let balance = c.get("balance").and_then(Value::as_i64).unwrap_or(0);
        Ok(Some(Money::from_minor(
            balance.saturating_neg().max(0),
            ever_one_core::Currency::Usd,
        )))
    }

    async fn subscription(&self, customer: &str) -> Result<SubscriptionSnapshot, OneError> {
        let subs = self.subscriptions(customer).await?;
        let pick = subs
            .iter()
            .find(|s| {
                map_status(s.get("status").and_then(Value::as_str).unwrap_or(""))
                    != SubscriptionStatus::Canceled
                    && map_status(s.get("status").and_then(Value::as_str).unwrap_or(""))
                        != SubscriptionStatus::None
            })
            .or_else(|| subs.first());
        Ok(pick.map_or_else(SubscriptionSnapshot::hobby, |s| self.snapshot_of(s)))
    }

    fn verify_webhook(
        &self,
        headers: &BTreeMap<String, String>,
        body: &[u8],
        now: OffsetDateTime,
    ) -> Result<ProviderEvent, OneError> {
        let Some(secret) = &self.webhook_secret else {
            return Err(OneError::NotConfigured(
                "no Stripe webhook signing secret is configured".into(),
            ));
        };
        webhook::verify_signature(
            secret,
            headers.get("stripe-signature").map(String::as_str),
            body,
            now,
        )?;
        webhook::route(body)
    }
}

fn checkout_of(session: &Value) -> Result<Checkout, OneError> {
    match (
        session.get("id").and_then(Value::as_str),
        session.get("url").and_then(Value::as_str),
    ) {
        (Some(id), Some(url)) => Ok(Checkout {
            id: id.to_owned(),
            url: url.to_owned(),
        }),
        _ => Err(upstream("a checkout session without an id or url")),
    }
}

/// The plugin.
#[derive(Default)]
pub struct StripePlugin;

impl StripePlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for StripePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        // No key, no provider: the installation runs without Stripe (self-hosting, R5).
        let Some(key) = env(&s.secret_key_env) else {
            return Ok(());
        };
        // R14: only the hosts the manifest declares, and the configured endpoint.
        let http = ever_one_outbound::builder(&MANIFEST, [&s.api_base])
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        let doubled = doubled_prices(&s);
        for var in &doubled {
            tracing::error!(
                var = %var,
                "payments-stripe: a plan's Price is also listed as a metered Price; it would bill \
                 its meter twice, so it is left out of checkouts"
            );
        }
        let prices: BTreeMap<String, String> = s
            .prices
            .iter()
            .filter_map(|(plan, var)| env(var).map(|price| (plan.clone(), price)))
            .collect();
        let mut metered = Vec::new();
        for var in s.metered_prices.iter().filter(|v| !doubled.contains(v)) {
            match env(var) {
                Some(price) if prices.values().any(|p| *p == price) => tracing::error!(
                    var = %var,
                    "payments-stripe: this metered Price is a plan's Price; left out of checkouts"
                ),
                Some(price) => metered.push(price),
                None => tracing::error!(
                    var = %var,
                    "payments-stripe: a metered Price is configured but its variable is unset; \
                     its meter's usage cannot be invoiced until it is set"
                ),
            }
        }
        let stripe = Stripe {
            http,
            base: s.api_base.trim_end_matches('/').to_owned(),
            key,
            webhook_secret: env(&s.webhook_secret_env),
            prices,
            metered,
            events: s.meter_events.clone(),
        };
        cx.resources()
            .require::<PaymentsProviders>(MANIFEST.id)?
            .register(Arc::new(stripe));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_billing_api::Meter;
    use ever_one_core::OneError;
    use ever_one_payments_api::{PaymentsProvider, SubscriptionStatus as S};
    use serde_json::json;

    use super::{
        Settings, Stripe, doubled_prices, map_status, plan_checkout_form, settings, top_up_form,
    };

    fn stripe() -> Stripe {
        Stripe {
            http: reqwest::Client::new(),
            base: "http://127.0.0.1:9".into(),
            key: "sk_test_x".into(),
            webhook_secret: None,
            prices: BTreeMap::from([
                ("pro".to_owned(), "price_pro".to_owned()),
                ("enterprise".to_owned(), "price_ent".to_owned()),
            ]),
            metered: Vec::new(),
            events: BTreeMap::new(),
        }
    }

    #[test]
    fn statuses_map_like_labs() {
        assert_eq!(map_status("active"), S::Active);
        assert_eq!(map_status("unpaid"), S::PastDue, "R35");
        assert_eq!(map_status("incomplete_expired"), S::Canceled);
        assert_eq!(map_status("paused"), S::Paused, "R121");
        assert_eq!(map_status("incomplete"), S::None);
    }

    #[test]
    fn snapshots_read_plan_and_period_from_either_place() {
        let s = stripe();
        let sub = json!({ "id": "sub_1", "status": "active", "cancel_at_period_end": true,
            "items": { "data": [{ "id": "si_1", "price": { "id": "price_ent" },
                "current_period_start": 1_760_000_000, "current_period_end": 1_762_600_000 }] } });
        let snap = s.snapshot_of(&sub);
        assert_eq!(
            snap.plan, "enterprise",
            "from the price when metadata is absent"
        );
        assert_eq!(snap.status, S::Active);
        assert!(snap.cancel_at_period_end);
        assert_eq!(
            snap.current_period_start.unwrap().unix_timestamp(),
            1_760_000_000
        );
        let sub = json!({ "id": "sub_2", "status": "trialing", "metadata": { "plan": "pro" },
            "current_period_start": 1, "current_period_end": 2, "items": { "data": [] } });
        let snap = s.snapshot_of(&sub);
        assert_eq!(snap.plan, "pro");
        assert_eq!(snap.current_period_end.unwrap().unix_timestamp(), 2);
        assert!(s.price("hobby").is_err(), "Hobby has no price");
    }

    #[test]
    fn every_billing_meter_has_a_default_stripe_event() {
        let events = Settings::default().meter_events;
        for meter in Meter::ALL {
            let event = events.get(meter.as_str());
            assert!(
                event.is_some_and(|e| e.starts_with("ever_")),
                "{} has no Stripe meter",
                meter.as_str()
            );
        }
        assert_eq!(events["builder_seconds"], "ever_builder_seconds");
        assert_eq!(events["control_plane_cents"], "ever_control_plane_cents");
        assert_eq!(
            Settings::default().metered_prices,
            ["STRIPE_PRICE_METER_CONTROL_PLANE"],
            "the control plane rides along on every plan checkout"
        );
        assert!(
            super::MANIFEST
                .env
                .contains(&"STRIPE_PRICE_METER_CONTROL_PLANE"),
            "R14: declared"
        );
    }

    #[tokio::test]
    async fn an_unmapped_meter_is_refused_not_skipped() {
        let s = stripe();
        let refused = s
            .report_usage(
                "cus_1",
                "builder_seconds",
                60,
                "builder:x:1",
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Invalid(_)), "{refused}");
        assert!(refused.to_string().contains("builder_seconds"), "{refused}");
    }

    #[test]
    fn operator_meter_events_merge_over_the_defaults() {
        let s =
            settings(&json!({ "meter_events": { "runner_seconds": "custom_runner" } })).unwrap();
        assert_eq!(
            s.meter_events["runner_seconds"], "custom_runner",
            "remapped"
        );
        assert_eq!(
            s.meter_events["builder_seconds"], "ever_builder_seconds",
            "the defaults stay"
        );
        assert_eq!(s.meter_events.len(), Meter::ALL.len());
        // A plan's Price is never also a metered one.
        let doubled =
            settings(&json!({ "metered_prices": ["STRIPE_PRICE_PRO", "OTHER"] })).unwrap();
        assert_eq!(doubled_prices(&doubled), ["STRIPE_PRICE_PRO"]);
        // An operator's list never drops the control plane's Price.
        assert_eq!(
            doubled.metered_prices,
            [
                "STRIPE_PRICE_METER_CONTROL_PLANE",
                "STRIPE_PRICE_PRO",
                "OTHER"
            ]
        );
        assert_eq!(doubled_prices(&Settings::default()), Vec::<String>::new());
    }

    #[test]
    fn a_plan_checkout_sends_no_quantity_for_its_metered_price() {
        let body = plan_checkout_form(
            "cus_1",
            "pro",
            "price_builder",
            &["price_control_plane".to_owned()],
            "https://x/ok",
            "https://x/no",
        );
        assert!(
            body.iter().all(|(k, _)| !k.contains("quantity")),
            "{body:?}"
        );
        let get = |key: &str| body.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("line_items[0][price]"), Some("price_builder"));
        assert_eq!(get("line_items[1][price]"), Some("price_control_plane"));
        assert_eq!(get("mode"), Some("subscription"));
        assert_eq!(get("subscription_data[metadata][plan]"), Some("pro"));
        // A subscription is invoiced every period by Stripe, which refuses `invoice_creation`
        // outside payment mode.
        assert!(
            body.iter().all(|(k, _)| !k.starts_with("invoice_creation")),
            "{body:?}"
        );
    }

    #[test]
    fn a_top_up_asks_stripe_for_an_invoice() {
        let body = top_up_form("cus_1", 1_234, "https://x/ok", "https://x/no");
        let get = |key: &str| body.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("mode"), Some("payment"));
        assert_eq!(get("invoice_creation[enabled]"), Some("true"));
        assert_eq!(
            get("invoice_creation[invoice_data][metadata][kind]"),
            Some("top_up")
        );
        // The seller's tax ID and footer come from the account's invoice settings.
        assert!(
            body.iter()
                .all(|(k, _)| !k.contains("account_tax_ids") && !k.contains("footer")),
            "{body:?}"
        );
    }

    #[test]
    fn a_top_up_is_charged_at_face_value() {
        let body = top_up_form("cus_1", 1_234, "https://x/ok", "https://x/no");
        let get = |key: &str| body.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("line_items[0][price_data][unit_amount]"), Some("1234"));
        assert_eq!(get("line_items[0][quantity]"), Some("1"));
        assert!(
            body.iter().all(|(k, _)| !k.starts_with("line_items[1]")),
            "one line: no fee line"
        );
        assert!(
            body.iter()
                .all(|(k, v)| !k.contains("fee") && !v.contains("fee") && !v.contains('%')),
            "{body:?}"
        );
    }
}
