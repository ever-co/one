//! Connections to the apps, kept for the next request. Without them every request would open a connection
//! of its own, and at A-H67-31's 500 requests a second the closed ones, which the computer keeps for a
//! while, would fill its ports to the app.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use hyper::client::conn::http1::SendRequest;

use super::Limits;
use super::app::Sent;

/// The kept connections, per app address.
pub(crate) struct Pool {
    idle: Mutex<HashMap<String, Vec<Idle>>>,
    closed: AtomicBool,
    limits: Limits,
}

struct Idle {
    send: SendRequest<Sent>,
    since: Instant,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kept = self
            .idle
            .lock()
            .map(|idle| idle.values().map(Vec::len).sum::<usize>());
        formatter
            .debug_struct("Pool")
            .field("kept", &kept.ok())
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Pool {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            idle: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            limits,
        })
    }

    /// A kept connection to `at` that may take a request now.
    pub(crate) fn take(&self, at: &str) -> Option<SendRequest<Sent>> {
        let mut idle = self.idle.lock().ok()?;
        let kept = idle.get_mut(at)?;
        while let Some(one) = kept.pop() {
            let fresh = one.since.elapsed() < self.limits.app_idle;
            if fresh && !one.send.is_closed() && one.send.is_ready() {
                return Some(one.send);
            }
        }
        None
    }

    /// Ends every kept connection, and keeps none from now on: the program drains.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut idle) = self.idle.lock() {
            idle.clear();
        }
    }

    fn keep(&self, at: String, send: SendRequest<Sent>) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let Ok(mut idle) = self.idle.lock() else {
            return;
        };
        let kept = idle.entry(at).or_default();
        kept.retain(|one| !one.send.is_closed());
        if kept.len() < self.limits.app_idle_connections {
            kept.push(Idle {
                send,
                since: Instant::now(),
            });
        }
    }
}

/// A connection that goes back to the pool once the answer on it was read to its end, unless its request
/// body was cut.
pub(crate) struct Back {
    pool: Arc<Pool>,
    at: String,
    send: SendRequest<Sent>,
    stalled: Arc<AtomicBool>,
}

impl Back {
    pub(crate) const fn new(
        pool: Arc<Pool>,
        at: String,
        send: SendRequest<Sent>,
        stalled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            pool,
            at,
            send,
            stalled,
        }
    }

    /// Back to the pool, as soon as the connection may take the next request; then it is kept for at most
    /// [`Limits::app_idle`]. A connection that does not get ready within that time is closed.
    pub(crate) fn give(self) {
        let Self {
            pool,
            at,
            mut send,
            stalled,
        } = self;
        let wait = pool.limits.app_idle;
        tokio::spawn(async move {
            let ready = tokio::time::timeout(wait, send.ready()).await;
            // A request cut in the middle leaves the app reading a body that will not end.
            if matches!(ready, Ok(Ok(()))) && !stalled.load(Ordering::SeqCst) {
                pool.keep(at, send);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pool_that_was_closed_keeps_nothing() {
        let pool = Pool::new(Limits::default());
        pool.close();
        assert!(pool.take("127.0.0.1:1").is_none());
        assert!(pool.idle.lock().is_ok_and(|idle| idle.is_empty()));
    }
}
