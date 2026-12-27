//! Server-sent events over the hub.
//!
//! One SSE connection per browser tab, multiplexing every topic the page asked for. Frames:
//!
//! - `event: message` — `data:` is the event envelope as JSON (`id`, `seq`, `topic`, `type`, `ts`,
//!   `data`); the SSE `id:` is `{topic}@{seq}` so the browser's `Last-Event-ID` names a resume point;
//! - `event: lagged` — the client fell behind and must re-fetch its snapshot;
//! - comment keep-alives every 15 seconds, so proxies keep the stream open.
//!
//! A stream ends after [`MAX_AGE`], or sooner when the caller's `end` resolves (a revocation the
//! server re-checked): the browser's `EventSource` reconnects on its own (resuming from
//! `Last-Event-ID`), and every reconnect is authorised afresh, so access removed mid-stream ends
//! with it.
//!
//! Deliveries are batched over a short window and coalesced ([`crate::CoalescePolicy`]), so a hot
//! gauge costs one frame per window rather than one per tick. Topic **authorisation** happens
//! before this is called; this module only streams what it was given.

use std::convert::Infallible;
use std::time::Duration;

use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures_core::Stream;
use tokio_stream::StreamExt as _;

use crate::coalesce::{CoalescePolicy, coalesce};
use crate::hub::{Delivery, Hub};

/// How long deliveries are gathered before a coalesced flush.
pub const FLUSH_WINDOW: Duration = Duration::from_millis(100);

/// The most deliveries one flush may carry.
pub const FLUSH_MAX: usize = 256;

/// The longest one stream stays open before the browser reconnects (and is authorised again).
pub const MAX_AGE: Duration = Duration::from_mins(15);

/// Opens an SSE response over `topics`. A `resumed` stream (the browser sent `Last-Event-ID`)
/// starts with `lagged`: events published while it was away are not replayed, so the page
/// re-fetches its snapshot instead of missing them. The stream ends at [`MAX_AGE`] or when `end`
/// resolves, whichever is first.
pub fn stream(
    hub: &Hub,
    topics: &[String],
    policy: CoalescePolicy,
    resumed: bool,
    end: impl std::future::Future<Output = ()> + Send + 'static,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>> + Send + 'static> {
    let merged = topics
        .iter()
        .map(|topic| hub.subscribe(topic).into_stream())
        .fold(
            Box::pin(tokio_stream::empty())
                as std::pin::Pin<Box<dyn Stream<Item = Delivery> + Send>>,
            |acc, next| Box::pin(acc.merge(next)),
        );

    let chunks = tokio_stream::StreamExt::chunks_timeout(merged, FLUSH_MAX, FLUSH_WINDOW);
    let deliveries = futures_util::StreamExt::flat_map(chunks, move |batch| {
        futures_util::stream::iter(coalesce(batch, &policy))
    });
    let frames = futures_util::StreamExt::map(deliveries, |delivery| Ok(frame(&delivery)));
    let catch_up =
        futures_util::stream::iter(resumed.then(|| Ok(frame(&Delivery::Lagged { skipped: 0 }))));
    let frames = futures_util::StreamExt::chain(catch_up, frames);
    let ends = async move {
        tokio::select! {
            () = tokio::time::sleep(MAX_AGE) => {}
            () = end => {}
        }
    };
    let frames = futures_util::StreamExt::take_until(frames, Box::pin(ends));

    Sse::new(frames).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

fn frame(delivery: &Delivery) -> SseEvent {
    match delivery {
        Delivery::Event(event) => {
            let data = serde_json::to_string(event.as_ref()).unwrap_or_else(|_| "{}".to_owned());
            SseEvent::default()
                .event("message")
                .id(format!("{}@{}", event.topic, event.seq))
                .data(data)
        }
        Delivery::Lagged { skipped } => SseEvent::default()
            .event("lagged")
            .data(format!("{{\"skipped\":{skipped}}}")),
    }
}
