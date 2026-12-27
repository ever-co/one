//! `ever-one-payments-api` — the payment provider seam (spec 004; rules R31–R36, R122–R125).
//!
//! `payments-stripe` (Stripe, the hosted default) and `payments-fake` (tests and self-hosting)
//! implement [`PaymentsProvider`] and register into [`PaymentsProviders`]. The `billing` and
//! `credits` plugins drive it; nothing else talks to a payment provider.
//!
//! Everything money is [`Money`] (i64 minor units). Webhook deliveries are **hints**: a
//! provider event names what changed, and billing converges by re-reading the subscription from
//! the provider (R36) — a duplicated or out-of-order delivery can never move state backwards.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{Money, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// A subscription's state as the provider reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    /// No paid subscription (Hobby).
    None,
    /// In a trial.
    Trialing,
    /// Paid and current.
    Active,
    /// A payment failed; access continues (R35).
    PastDue,
    /// Ended; Hobby limits apply (R126).
    Canceled,
    /// Paused by the provider (the Enterprise trial, R121).
    Paused,
}

impl SubscriptionStatus {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Trialing => "trialing",
            Self::Active => "active",
            Self::PastDue => "past_due",
            Self::Canceled => "canceled",
            Self::Paused => "paused",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "none" => Self::None,
            "trialing" => Self::Trialing,
            "active" => Self::Active,
            "past_due" => Self::PastDue,
            "canceled" => Self::Canceled,
            "paused" => Self::Paused,
            _ => return None,
        })
    }
}

/// What the provider says about a customer's subscription, read back on every change (R36).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubscriptionSnapshot {
    /// The provider's subscription id.
    pub id: Option<String>,
    /// The plan key (`hobby`, `pro`, `enterprise`).
    pub plan: String,
    /// The status.
    pub status: SubscriptionStatus,
    /// When the current period started.
    #[serde(with = "time::serde::rfc3339::option")]
    pub current_period_start: Option<OffsetDateTime>,
    /// When the current period ends.
    #[serde(with = "time::serde::rfc3339::option")]
    pub current_period_end: Option<OffsetDateTime>,
    /// It ends at the period's end.
    pub cancel_at_period_end: bool,
}

impl SubscriptionSnapshot {
    /// No subscription: Hobby (R31: no card needed).
    #[must_use]
    pub fn hobby() -> Self {
        Self {
            id: None,
            plan: "hobby".into(),
            status: SubscriptionStatus::None,
            current_period_start: None,
            current_period_end: None,
            cancel_at_period_end: false,
        }
    }
}

/// A hosted checkout the person is sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checkout {
    /// The provider's session id (also the top-up's idempotency key).
    pub id: String,
    /// Where to send the browser.
    pub url: String,
}

/// What a verified webhook delivery says changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    /// The provider's own event id (dedupe key) and what it is about.
    Hint {
        /// The provider event id.
        id: String,
        /// The customer it concerns.
        customer: String,
        /// What happened.
        kind: HintKind,
    },
    /// A delivery this platform does not act on (acknowledged with 200).
    Ignored,
}

/// The kinds of change billing reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintKind {
    /// The subscription changed (created, updated, deleted, paused, resumed, invoice outcome).
    Subscription,
    /// A top-up checkout completed for this amount (granted once per session).
    TopUp {
        /// The checkout session.
        session: String,
        /// The amount paid.
        amount: Money,
    },
    /// A trial is about to end (the Enterprise trial pauses rather than charges, R121).
    TrialEnding,
}

/// A payment provider.
#[async_trait]
pub trait PaymentsProvider: Send + Sync {
    /// Stable id: `stripe`, `fake`.
    fn id(&self) -> &str;

    /// The provider's customer for a workspace, created on first use.
    ///
    /// # Errors
    /// Provider failures.
    async fn ensure_customer(
        &self,
        workspace: WorkspaceId,
        email: &str,
        name: &str,
    ) -> Result<String, OneError>;

    /// A hosted checkout that starts (or upgrades to) `plan`.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a plan without a price; provider failures.
    async fn checkout_plan(
        &self,
        customer: &str,
        plan: &str,
        success_url: &str,
        cancel_url: &str,
    ) -> Result<Checkout, OneError>;

    /// Moves an existing subscription to `plan` (prorated by the provider).
    ///
    /// # Errors
    /// Provider failures.
    async fn change_plan(
        &self,
        customer: &str,
        plan: &str,
    ) -> Result<SubscriptionSnapshot, OneError>;

    /// Cancels, at the period's end or now.
    ///
    /// # Errors
    /// Provider failures.
    async fn cancel(
        &self,
        customer: &str,
        at_period_end: bool,
    ) -> Result<SubscriptionSnapshot, OneError>;

    /// The provider's billing portal (invoices, payment methods).
    ///
    /// # Errors
    /// Provider failures.
    async fn portal_url(&self, customer: &str, return_url: &str) -> Result<String, OneError>;

    /// A hosted checkout for a prepaid top-up at face value (R125: no fee).
    ///
    /// # Errors
    /// Provider failures.
    async fn checkout_top_up(
        &self,
        customer: &str,
        amount: Money,
        success_url: &str,
        cancel_url: &str,
    ) -> Result<Checkout, OneError>;

    /// Reports metered usage (idempotent on `identifier`).
    ///
    /// # Errors
    /// Provider failures.
    async fn report_usage(
        &self,
        customer: &str,
        meter: &str,
        quantity: i64,
        identifier: &str,
        at: OffsetDateTime,
    ) -> Result<(), OneError>;

    /// Credits `amount` to the customer once per `reference` (a completed top-up): the provider
    /// applies it to the next invoices.
    ///
    /// # Errors
    /// Provider failures.
    async fn grant_credit(
        &self,
        customer: &str,
        amount: Money,
        reference: &str,
    ) -> Result<(), OneError>;

    /// The customer's prepaid credit balance as the provider records it, `None` when the platform's
    /// own ledger is the record (R125).
    ///
    /// # Errors
    /// Provider failures.
    async fn credit_balance(&self, customer: &str) -> Result<Option<Money>, OneError>;

    /// Reads the subscription back (the source of truth, R36).
    ///
    /// # Errors
    /// Provider failures.
    async fn subscription(&self, customer: &str) -> Result<SubscriptionSnapshot, OneError>;

    /// Verifies a webhook delivery (signature, timestamp tolerance) and names what it is about.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a bad signature (answered 400); [`OneError::NotConfigured`]
    /// without a webhook secret.
    fn verify_webhook(
        &self,
        headers: &BTreeMap<String, String>,
        body: &[u8],
        now: OffsetDateTime,
    ) -> Result<ProviderEvent, OneError>;
}

/// The registry of configured providers.
#[derive(Clone, Default)]
pub struct PaymentsProviders {
    inner: Arc<RwLock<Vec<Arc<dyn PaymentsProvider>>>>,
}

impl std::fmt::Debug for PaymentsProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaymentsProviders").finish_non_exhaustive()
    }
}

impl PaymentsProviders {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider (replacing one with the same id).
    pub fn register(&self, provider: Arc<dyn PaymentsProvider>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|p| p.id() != provider.id());
        list.push(provider);
    }

    /// The provider to use: `id` if given, else the last registered (Stripe registers after the
    /// fake, so a configured Stripe wins).
    #[must_use]
    pub fn pick(&self, id: Option<&str>) -> Option<Arc<dyn PaymentsProvider>> {
        let list = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        match id {
            Some(id) => list.iter().find(|p| p.id() == id).cloned(),
            None => list.last().cloned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SubscriptionStatus;

    #[test]
    fn statuses_round_trip() {
        for s in [
            SubscriptionStatus::None,
            SubscriptionStatus::Trialing,
            SubscriptionStatus::Active,
            SubscriptionStatus::PastDue,
            SubscriptionStatus::Canceled,
            SubscriptionStatus::Paused,
        ] {
            assert_eq!(SubscriptionStatus::parse(s.as_str()), Some(s));
        }
        assert_eq!(super::SubscriptionSnapshot::hobby().plan, "hobby");
    }
}
