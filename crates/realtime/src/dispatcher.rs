//! Outbox → hub.
//!
//! The dispatcher is the only publisher into the hub. It reads committed outbox rows in commit
//! order, projects each one ([`PublicProjection`]), publishes it, and marks the batch delivered.
//! Delivery is **at least once**: a crash between publishing and marking re-delivers the batch on
//! the next pass, and consumers dedupe by event id.

use std::time::Duration;

use ever_one_core::OutboxSource;
use tracing::{debug, warn};

use crate::hub::Hub;
use crate::public::PublicProjection;

/// How many rows one pass may claim.
pub const BATCH_SIZE: i64 = 128;

/// What one pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PassReport {
    /// Events read from the source.
    pub read: usize,
    /// Events that reached at least one subscriber.
    pub published: usize,
    /// Rows the source marked delivered.
    pub marked: u64,
}

impl PassReport {
    /// Whether the pass found nothing to do.
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        self.read == 0
    }
}

/// Moves committed events from the outbox into the hub.
pub struct Dispatcher<S: OutboxSource> {
    source: S,
    hub: Hub,
    projection: PublicProjection,
}

impl<S: OutboxSource> Dispatcher<S> {
    /// Builds a dispatcher. The projection is a required argument: there is no way to wire one
    /// that publishes raw payloads by saying nothing.
    pub const fn new(source: S, hub: Hub, projection: PublicProjection) -> Self {
        Self {
            source,
            hub,
            projection,
        }
    }

    /// Runs one pass: read a batch, publish it, mark it delivered.
    ///
    /// # Errors
    /// Propagates a source failure; the rows stay undelivered and the next pass retries them.
    pub async fn run_once(&self) -> ever_one_core::Result<PassReport> {
        let events = self.source.undispatched(BATCH_SIZE).await?;
        if events.is_empty() {
            return Ok(PassReport::default());
        }
        let ids: Vec<ulid::Ulid> = events.iter().map(|event| event.id).collect();
        let mut published = 0;
        for event in events {
            published += usize::from(self.hub.publish(self.projection.redact(event)) > 0);
        }
        let marked = self.source.mark_dispatched(&ids).await?;
        let report = PassReport {
            read: ids.len(),
            published,
            marked,
        };
        debug!(?report, "dispatcher pass");
        Ok(report)
    }

    /// Runs until cancelled, sleeping `idle_delay` whenever there is nothing to do. A failed pass
    /// is logged and retried — the dispatcher going quietly missing would freeze every live screen.
    pub async fn run(&self, idle_delay: Duration, cancel: tokio_util::sync::CancellationToken) {
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let idle = match self.run_once().await {
                Ok(report) => report.is_idle(),
                Err(error) => {
                    warn!(%error, "dispatcher pass failed; retrying");
                    true
                }
            };
            if idle {
                tokio::select! {
                    () = tokio::time::sleep(idle_delay) => {},
                    () = cancel.cancelled() => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use ever_one_core::{Event, OneError, OutboxSource};
    use serde_json::json;
    use time::macros::datetime;
    use ulid::Ulid;

    use super::Dispatcher;
    use crate::hub::{Delivery, Hub};
    use crate::public::PublicProjection;

    #[derive(Default)]
    struct Memory {
        rows: Mutex<Vec<(Event, bool)>>,
        fail: Mutex<bool>,
    }

    impl Memory {
        fn push(&self, topic: &str, data: serde_json::Value) -> Ulid {
            let id = Ulid::new();
            let mut rows = self.rows.lock().expect("lock");
            let seq = u64::try_from(rows.len()).expect("fits") + 1;
            rows.push((
                Event::new(
                    id,
                    seq,
                    topic,
                    "hello.greeted",
                    datetime!(2026-10-20 12:00 UTC),
                    data,
                ),
                false,
            ));
            id
        }
    }

    #[async_trait]
    impl OutboxSource for Memory {
        async fn undispatched(&self, limit: i64) -> ever_one_core::Result<Vec<Event>> {
            if *self.fail.lock().expect("lock") {
                return Err(OneError::Upstream {
                    service: "postgres".into(),
                    message: "down".into(),
                });
            }
            let limit = usize::try_from(limit).expect("positive");
            Ok(self
                .rows
                .lock()
                .expect("lock")
                .iter()
                .filter(|(_, sent)| !sent)
                .take(limit)
                .map(|(e, _)| e.clone())
                .collect())
        }

        async fn mark_dispatched(&self, ids: &[Ulid]) -> ever_one_core::Result<u64> {
            let mut marked = 0;
            for (event, sent) in self.rows.lock().expect("lock").iter_mut() {
                if ids.contains(&event.id) && !*sent {
                    *sent = true;
                    marked += 1;
                }
            }
            Ok(marked)
        }
    }

    fn projection() -> PublicProjection {
        PublicProjection::nothing().publishing("hello.greeted", &["name"])
    }

    #[tokio::test]
    async fn a_committed_event_reaches_a_live_subscriber_projected_and_is_marked() {
        let source = Arc::new(Memory::default());
        let hub = Hub::new();
        let mut subscriber = hub.subscribe("hello:greetings");
        source.push(
            "hello:greetings",
            json!({ "name": "Ana", "ip": "10.0.0.1" }),
        );

        let dispatcher = Dispatcher::new(Arc::clone(&source), hub, projection());
        let report = dispatcher.run_once().await.expect("pass");
        assert_eq!((report.read, report.published, report.marked), (1, 1, 1));

        match subscriber.recv().await {
            Some(Delivery::Event(event)) => assert_eq!(event.data, json!({ "name": "Ana" })),
            other => panic!("expected an event, got {other:?}"),
        }
        assert!(dispatcher.run_once().await.expect("pass").is_idle());
    }

    #[tokio::test]
    async fn a_failed_pass_leaves_the_rows_undelivered() {
        let source = Arc::new(Memory::default());
        source.push("t", json!({}));
        *source.fail.lock().expect("lock") = true;
        let dispatcher = Dispatcher::new(Arc::clone(&source), Hub::new(), projection());
        assert!(dispatcher.run_once().await.is_err());
        *source.fail.lock().expect("lock") = false;
        assert_eq!(dispatcher.run_once().await.expect("pass").marked, 1);
    }

    #[tokio::test]
    async fn the_loop_stops_when_cancelled() {
        let dispatcher = Dispatcher::new(Arc::new(Memory::default()), Hub::new(), projection());
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        dispatcher
            .run(std::time::Duration::from_millis(5), cancel)
            .await;
    }
}
