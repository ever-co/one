//! `ever-one-webhooks-api` — the outgoing-webhook sender slot (spec 001 D6).
//!
//! The `webhooks` plugin delivers first-party by default: its own endpoints, signing, retries
//! and log. A sender plugin (`webhooks-svix`) can take over delivery: `webhooks` then hands every
//! catalogued team event to the installed [`WebhookSender`], and endpoint management moves to
//! the sender's portal. Payloads are the same Standard Webhooks bodies either way.

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde_json::Value;

/// One message to deliver to a team's endpoints.
#[derive(Debug, Clone, PartialEq)]
pub struct OutgoingMessage {
    /// Stable per source event (the dedupe and idempotency key).
    pub id: String,
    /// The team whose endpoints receive it.
    pub workspace: WorkspaceId,
    /// The event type (`project.created`).
    pub event_type: String,
    /// The Standard Webhooks body: `{ "type", "timestamp", "data" }`.
    pub payload: Value,
}

/// Delivers messages on the platform's behalf.
#[async_trait]
pub trait WebhookSender: Send + Sync {
    /// Stable id (`svix`).
    fn id(&self) -> &str;

    /// Hands a message over for delivery (idempotent on [`OutgoingMessage::id`]).
    ///
    /// # Errors
    /// Upstream failures (the caller retries).
    async fn send(&self, message: &OutgoingMessage) -> Result<(), OneError>;

    /// A short-lived link to the sender's endpoint portal for `workspace`.
    ///
    /// # Errors
    /// Upstream failures.
    async fn portal_url(&self, workspace: WorkspaceId) -> Result<String, OneError>;
}

/// The slot a sender plugin fills (first-party delivery when empty).
#[derive(Clone, Default)]
pub struct WebhookSenders {
    inner: ever_one_core::BoundSlot<dyn WebhookSender>,
}

ever_one_core::single_provider_slot!(WebhookSenders, inner, dyn WebhookSender);

impl std::fmt::Debug for WebhookSenders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookSenders").finish_non_exhaustive()
    }
}

impl WebhookSenders {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the sender.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, sender: Arc<dyn WebhookSender>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(sender)
    }

    /// The installed sender, if any.
    #[must_use]
    pub fn get(&self) -> Option<Arc<dyn WebhookSender>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
