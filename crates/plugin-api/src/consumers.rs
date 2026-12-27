//! Durable event consumers.
//!
//! A consumer reads **committed** events from the outbox, at least once, with its own cursor —
//! independent of the real-time hub (which is best-effort fan-out to open screens). Notifications,
//! outgoing webhooks, search indexing and analytics are consumers. A consumer that fails leaves its
//! cursor where it was and is retried; it must therefore be idempotent (dedupe by event id).
//!
//! Events arrive in the order their writing transactions took their ids, then by event id. That is
//! neither commit order nor, always, a topic's own order (`seq`): two writers of one topic can
//! arrive inverted. A consumer that applies state from an event re-reads the source of truth, or
//! keeps the `seq` it last applied, rather than trusting arrival order.

use async_trait::async_trait;
use ever_one_core::{Event, OneError};

/// Consumes committed events.
#[async_trait]
pub trait EventConsumer: Send + Sync {
    /// A stable, unique name — the cursor's key (`notifications.inbox`).
    fn name(&self) -> &'static str;

    /// Whether this consumer wants an event type (cheap; called for every event).
    fn wants(&self, event_type: &str) -> bool;

    /// Every event type this consumer [`wants`](Self::wants), when they are a list (spec 056
    /// decision 28a). The replica records it in `one_replica`, so that during a rolling upgrade a
    /// pass of an older build stops before an event of a type only this newer build wants, instead
    /// of moving the shared cursor past it for good. `None` (the default): what it wants is a rule,
    /// not a list, and no pass of an older build waits for it.
    fn declares(&self) -> Option<Vec<String>> {
        None
    }

    /// Handles one event.
    ///
    /// # Errors
    /// Any error stops the batch; the cursor does not advance past this event.
    async fn handle(&self, event: &Event) -> Result<(), OneError>;

    /// Handles one pass's events (those it [`wants`](Self::wants), in order). A consumer that can
    /// do a pass's work in fewer round trips (one transaction, its reads once) overrides it; the
    /// default hands each event to [`handle`](Self::handle).
    ///
    /// # Errors
    /// The first event not handled, by its index in `events`, with its error: every event before
    /// it is handled (committed), none after it is. The worker records the failure on that event
    /// and passes it again, or moves past it once it is dead-lettered.
    async fn handle_batch(&self, events: &[Event]) -> Result<(), BatchFailure> {
        for (index, event) in events.iter().enumerate() {
            self.handle(event)
                .await
                .map_err(|error| BatchFailure { index, error })?;
        }
        Ok(())
    }
}

/// Where a pass stopped: the index of the first event not handled, and why.
#[derive(Debug)]
pub struct BatchFailure {
    /// Its index in the pass's events.
    pub index: usize,
    /// Its error.
    pub error: OneError,
}
