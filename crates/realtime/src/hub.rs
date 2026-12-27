//! The process-local fan-out hub.
//!
//! A topic is a `tokio::sync::broadcast` channel with a **fixed capacity**. A subscriber that falls
//! more than [`CHANNEL_CAPACITY`] events behind is told it lagged (and must resynchronise from a
//! snapshot) instead of buffering without bound — the unbounded alternative is how one stalled
//! browser tab takes down the node for everyone (`clippy.toml` bans `unbounded_channel` for this).
//!
//! The hub only accepts a [`PublicEvent`], which only [`crate::PublicProjection::redact`] can
//! make: nothing reaches a subscriber without passing the per-plugin field allow-list.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use ever_one_core::Event;
use tokio::sync::broadcast;

use crate::public::PublicEvent;

/// How many events a subscriber may fall behind before it is told to resynchronise.
pub const CHANNEL_CAPACITY: usize = 256;

/// What a subscriber receives.
#[derive(Debug, Clone)]
pub enum Delivery {
    /// A committed fact.
    Event(Arc<Event>),
    /// The subscriber fell behind and missed `skipped` events; it must resynchronise. Never
    /// silently dropped — the point of the bound is that the client learns.
    Lagged {
        /// How many events were missed.
        skipped: u64,
    },
}

/// Process-local fan-out.
#[derive(Debug, Clone, Default)]
pub struct Hub {
    topics: Arc<Mutex<HashMap<String, broadcast::Sender<Arc<Event>>>>>,
}

impl Hub {
    /// An empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribes to a topic, creating it if nobody has used it yet.
    #[must_use]
    pub fn subscribe(&self, topic: &str) -> Subscriber {
        let mut topics = self.topics.lock().unwrap_or_else(PoisonError::into_inner);
        let sender = topics
            .entry(topic.to_owned())
            .or_insert_with(|| broadcast::channel(CHANNEL_CAPACITY).0);
        Subscriber {
            receiver: sender.subscribe(),
        }
    }

    /// Publishes a projected event to its topic. Returns how many subscribers received it; zero
    /// is normal — the event is durable in the outbox regardless.
    pub fn publish(&self, event: PublicEvent) -> usize {
        let event = Arc::new(event.into_event());
        let topics = self.topics.lock().unwrap_or_else(PoisonError::into_inner);
        topics
            .get(&event.topic)
            .map_or(0, |sender| sender.send(event).unwrap_or(0))
    }

    /// How many topics currently exist in this process.
    #[must_use]
    pub fn topic_count(&self) -> usize {
        self.topics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Drops topics nobody is listening to. Safe at any time; durability lives in the outbox.
    pub fn prune(&self) -> usize {
        let mut topics = self.topics.lock().unwrap_or_else(PoisonError::into_inner);
        let before = topics.len();
        topics.retain(|_, sender| sender.receiver_count() > 0);
        before - topics.len()
    }
}

/// One subscriber's end of a topic.
#[derive(Debug)]
pub struct Subscriber {
    receiver: broadcast::Receiver<Arc<Event>>,
}

impl Subscriber {
    /// Consumes the subscriber into an async stream of deliveries; the lag signal survives.
    pub fn into_stream(self) -> impl futures_core::Stream<Item = Delivery> + Send + 'static {
        use tokio_stream::StreamExt as _;
        tokio_stream::wrappers::BroadcastStream::new(self.receiver).map(|result| match result {
            Ok(event) => Delivery::Event(event),
            Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(skipped)) => {
                Delivery::Lagged { skipped }
            }
        })
    }

    /// Waits for the next delivery. `None` only when the topic was dropped.
    pub async fn recv(&mut self) -> Option<Delivery> {
        match self.receiver.recv().await {
            Ok(event) => Some(Delivery::Event(event)),
            Err(broadcast::error::RecvError::Lagged(skipped)) => Some(Delivery::Lagged { skipped }),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

/// Several topics as one subscription, in arrival order.
pub struct Subscribers(std::pin::Pin<Box<dyn futures_core::Stream<Item = Delivery> + Send>>);

impl std::fmt::Debug for Subscribers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Subscribers")
    }
}

impl Hub {
    /// Subscribes to every topic in `topics` at once.
    #[must_use]
    pub fn subscribe_all(&self, topics: &[String]) -> Subscribers {
        use tokio_stream::StreamExt as _;
        Subscribers(
            topics
                .iter()
                .map(|topic| self.subscribe(topic).into_stream())
                .fold(
                    Box::pin(tokio_stream::empty())
                        as std::pin::Pin<Box<dyn futures_core::Stream<Item = Delivery> + Send>>,
                    |acc, next| Box::pin(acc.merge(next)),
                ),
        )
    }
}

impl Subscribers {
    /// Waits for the next delivery on any of the topics. `None` once every topic was dropped.
    pub async fn recv(&mut self) -> Option<Delivery> {
        use tokio_stream::StreamExt as _;
        self.0.next().await
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::Event;
    use serde_json::json;
    use time::macros::datetime;
    use ulid::Ulid;

    use super::{CHANNEL_CAPACITY, Delivery, Hub};
    use crate::public::PublicEvent;

    fn event(topic: &str, seq: u64) -> PublicEvent {
        PublicEvent::unprojected_for_test(Event::new(
            Ulid::new(),
            seq,
            topic,
            "hello.greeted",
            datetime!(2026-10-20 12:00 UTC),
            json!({ "n": seq }),
        ))
    }

    #[tokio::test]
    async fn a_published_event_reaches_its_subscriber() {
        let hub = Hub::new();
        let mut subscriber = hub.subscribe("hello:greetings");
        assert_eq!(hub.publish(event("hello:greetings", 1)), 1);
        match subscriber.recv().await {
            Some(Delivery::Event(e)) => assert_eq!(e.seq, 1),
            other => panic!("expected an event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn topics_are_isolated() {
        let hub = Hub::new();
        let mut a = hub.subscribe("ws:a");
        let _b = hub.subscribe("ws:b");
        assert_eq!(hub.publish(event("ws:b", 1)), 1);
        assert_eq!(hub.publish(event("ws:a", 2)), 1);
        match a.recv().await {
            Some(Delivery::Event(e)) => assert_eq!(e.topic, "ws:a"),
            other => panic!("expected ws:a, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_stalled_subscriber_is_told_it_lagged() {
        let hub = Hub::new();
        let mut slow = hub.subscribe("t");
        let over = u64::try_from(CHANNEL_CAPACITY).expect("fits") + 10;
        for seq in 0..over {
            hub.publish(event("t", seq));
        }
        assert!(matches!(
            slow.recv().await,
            Some(Delivery::Lagged { skipped: 10 })
        ));
    }

    #[tokio::test]
    async fn publishing_to_nobody_is_not_an_error() {
        assert_eq!(Hub::new().publish(event("nobody", 1)), 0);
    }

    #[tokio::test]
    async fn pruning_drops_only_unlistened_topics() {
        let hub = Hub::new();
        let _kept = hub.subscribe("kept");
        drop(hub.subscribe("gone"));
        assert_eq!(hub.prune(), 1);
        assert_eq!(hub.topic_count(), 1);
    }
}
