//! The event envelope.
//!
//! **One envelope, four surfaces.** An event committed to the transactional outbox is delivered
//! to in-app SSE streams, to notification workflows, to integrator webhooks and to the activity
//! feed — all carrying the same `id`, so a consumer can dedupe across surfaces and a replay is
//! indistinguishable from the original.
//!
//! Two properties are load-bearing:
//!
//! - **An event on the wire is a fact already committed to Postgres**, because it is published
//!   from an outbox row written in the same transaction as the domain change. Nothing publishes
//!   directly.
//! - **Payloads are facts, not renderings** — amounts, ranks, identifiers, timestamps. The client
//!   owns presentation, so a copy change never breaks a webhook consumer.
//!
//! Integrator contract: **order by (`topic`, `seq`); dedupe by `id`.**

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use ulid::Ulid;

/// A topic: the fan-out key a subscriber attaches to.
///
/// Free-form by design (`ws:01J9…:projects`, `project:01J9…:deployments`, `user:01J9…`), because
/// plugins own their own namespaces. The convention is `{scope}:{id}[:{facet}]`; the first two
/// segments are what a subscription is authorised against.
pub type Topic = String;

/// The type of an event, e.g. `project.created` or `member.invited`, namespaced by the emitting
/// plugin.
pub type EventType = String;

/// A committed fact, ready for delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Idempotency key, assigned when the outbox row is written. A webhook retry, an SSE replay
    /// and a feed backfill all carry the same `id`.
    pub id: Ulid,
    /// Monotonic, gapless position **within a topic**. Consumers resume from the last `seq` they
    /// saw; a gap means the consumer fell out of the replay window and must resynchronise.
    pub seq: u64,
    /// The fan-out key.
    pub topic: Topic,
    /// What happened.
    #[serde(rename = "type")]
    pub event_type: EventType,
    /// When it happened, UTC, from the injected clock — never from `SystemTime::now()`, so tests
    /// are deterministic.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// The facts. Shape is owned by the emitting plugin and versioned with its contract.
    pub data: serde_json::Value,
}

impl Event {
    /// Builds an event. `seq` is assigned by the outbox, not by the caller.
    #[must_use]
    pub fn new(
        id: Ulid,
        seq: u64,
        topic: impl Into<Topic>,
        event_type: impl Into<EventType>,
        ts: OffsetDateTime,
        data: serde_json::Value,
    ) -> Self {
        Self {
            id,
            seq,
            topic: topic.into(),
            event_type: event_type.into(),
            ts,
            data,
        }
    }

    /// Whether this is a control frame (`sys.*`).
    ///
    /// Control frames — resynchronisation hints, heartbeats, snapshot demands — are transport
    /// concerns. They are **never persisted and never webhooked**, so an integrator's event log
    /// contains only business facts.
    #[must_use]
    pub fn is_control(&self) -> bool {
        self.event_type.starts_with("sys.")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;
    use ulid::Ulid;

    use super::Event;

    fn fixture() -> Event {
        Event::new(
            Ulid::from_string("01J9W6ZZZZZZZZZZZZZZZZZZZZ").expect("valid fixture ULID"),
            18_343,
            "project:01J9W6AAAAAAAAAAAAAAAAAAAA",
            "deployment.ready",
            datetime!(2026-08-28 14:03:22 UTC),
            json!({
                "deployment_id": "01J9W6BBBBBBBBBBBBBBBBBBBB",
                "env": "production",
                "url": "https://one-acme.ever.app"
            }),
        )
    }

    /// The wire format is a published contract: SSE clients, webhook consumers and the feed all
    /// parse it. This test pins the exact JSON so that any schema drift shows up as a red diff in
    /// review rather than as a broken integrator in production.
    #[test]
    fn wire_format_is_pinned() {
        let value = serde_json::to_value(fixture()).expect("serialises");
        assert_eq!(
            value,
            json!({
                "id": "01J9W6ZZZZZZZZZZZZZZZZZZZZ",
                "seq": 18_343,
                "topic": "project:01J9W6AAAAAAAAAAAAAAAAAAAA",
                "type": "deployment.ready",
                "ts": "2026-08-28T14:03:22Z",
                "data": {
                    "deployment_id": "01J9W6BBBBBBBBBBBBBBBBBBBB",
                    "env": "production",
                    "url": "https://one-acme.ever.app"
                }
            })
        );
    }

    #[test]
    fn round_trips() {
        let original = fixture();
        let text = serde_json::to_string(&original).expect("serialises");
        let parsed: Event = serde_json::from_str(&text).expect("deserialises");
        assert_eq!(parsed, original);
    }

    #[test]
    fn control_frames_are_distinguishable_from_facts() {
        assert!(!fixture().is_control());
        let mut control = fixture();
        control.event_type = "sys.resync".into();
        assert!(control.is_control());
    }
}
