//! Changes on the host, said to One as they happen (spec 080 / H59).
//!
//! The agent follows the host's feed of changes ([`Watch`]: the container engine's event stream,
//! filtered to containers, networks and volumes that come, go or change state) and says each
//! burst of changes to One as one `inventory.changed` event ([`CHANGED_EVENT`]): the first change
//! waits until the feed has been quiet for [`QUIET`], and at most [`LONGEST`], so a storm of engine
//! events is one event. One then scans the server (at most once per place in its own rate window).
//! The event carries nothing: what changed is the scan's to find.
//!
//! - **The feed does not open, or it ended** (the engine is not up yet at boot, restarts or is
//!   upgraded; its socket is not there yet; this process may not open it; the engine refuses its
//!   event stream): the agent tries again after 1, 2, 4, … s ([`FIRST_REOPEN`]), then every
//!   [`LONGEST_REOPEN`], for as long as it runs. It never stops watching, and an attempt costs one
//!   connect. The first failure of an outage is said once in its log, and the feed's return once;
//!   meanwhile the host is scanned on its schedule. No engine socket at all (a host with no
//!   container engine) is said at info, any other failure as a warning.
//! - **The feed opened**: anything may have changed while it was closed (an engine that restarts
//!   stops and starts containers while no stream is open), so the agent says one change. The
//!   first open at start says one too: the host may have changed while the agent was not running
//!   (a restart, an upgrade, a reboot of the host, after which a container with no restart
//!   policy is gone), and One scans a server it scanned before only on its schedule. A feed that
//!   ends within [`STEADY`] of opening counts as a failed attempt, so a feed that keeps ending
//!   says its change at most once per [`LONGEST_REOPEN`].
//! - **The link to One is down**: one change waits in the outbox, however many bursts there were
//!   ([`Outbox::event_once`]); one that finds the outbox full is left out, and the next change is
//!   said again.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ever_one_discovery_api::{CHANGED_EVENT, Feed, NotWatched, Watch};
use ever_one_node_proto::frame::Event;
use tokio_util::sync::CancellationToken;

use crate::link::Outbox;

/// How long the feed stays quiet before a burst of changes is said.
pub const QUIET: Duration = Duration::from_secs(1);

/// The longest a burst waits before it is said, however long it lasts.
pub const LONGEST: Duration = Duration::from_secs(5);

/// A feed open this long that ends was steady: the next attempt to open it waits
/// [`FIRST_REOPEN`] again.
pub const STEADY: Duration = Duration::from_mins(1);

/// The wait before the first attempt to open the feed again; each next attempt waits twice as
/// long, up to [`LONGEST_REOPEN`].
pub const FIRST_REOPEN: Duration = Duration::from_secs(1);

/// The longest wait between two attempts to open the feed.
pub const LONGEST_REOPEN: Duration = Duration::from_secs(30);

/// Follows `watch` and says its changes into `outbox` until `cancel` fires.
pub async fn run(watch: Arc<dyn Watch>, outbox: Arc<Outbox>, cancel: CancellationToken) {
    follow(watch, outbox, cancel).await;
}

/// The wait before an attempt to open the feed, after `failed` attempts in a row that gave no
/// steady feed.
fn wait(failed: u32) -> Duration {
    FIRST_REOPEN
        .saturating_mul(2_u32.saturating_pow(failed.saturating_sub(1)))
        .min(LONGEST_REOPEN)
}

/// [`run`]: returns only when `cancel` fires.
pub(crate) async fn follow(watch: Arc<dyn Watch>, outbox: Arc<Outbox>, cancel: CancellationToken) {
    // Attempts in a row that gave no steady feed: how long the next one waits.
    let mut failed: u32 = 0;
    // No attempt was made yet: the first open says so in the log.
    let mut first = true;
    // An outage was said in the log, and its end is not yet.
    let mut down = false;
    loop {
        if failed > 0 {
            tokio::select! {
                () = tokio::time::sleep(wait(failed)) => {}
                () = cancel.cancelled() => return,
            }
        }
        let opened = tokio::select! {
            opened = watch.open() => opened,
            () = cancel.cancelled() => return,
        };
        let mut feed = match opened {
            Ok(feed) => feed,
            Err(why) => {
                if !down {
                    down = true;
                    if why == NotWatched::Absent {
                        // A host with no engine: nothing to warn of.
                        tracing::info!(
                            reason = %why,
                            "discovery: no engine's event stream to watch, so a change on this \
                             host is seen at its next scheduled scan; an engine is looked for \
                             every 30 s at most"
                        );
                    } else {
                        tracing::warn!(
                            reason = %why,
                            "discovery: the engine's event stream could not be opened, so a \
                             change on this host is seen at its next scheduled scan; it is tried \
                             again every 30 s at most"
                        );
                    }
                }
                first = false;
                failed = failed.saturating_add(1);
                continue;
            }
        };
        if down {
            down = false;
            tracing::info!("discovery: the engine's event stream is open again");
        } else if first {
            tracing::info!("discovery: watching the engine's events; a change is said to One");
        }
        // The feed was closed: what changed meanwhile was not seen. Before the first open, that is
        // while the agent was not running (a restart, an upgrade, a reboot of the host), and One
        // scans a server it scanned before only on its schedule.
        let _ = outbox.event_once(changed());
        first = false;
        let since = tokio::time::Instant::now();
        if bursts(feed.as_mut(), &outbox, &cancel).await.is_none() {
            return;
        }
        tracing::debug!("discovery: the engine's event stream ended; it is opened again");
        failed = if since.elapsed() >= STEADY {
            1
        } else {
            failed.saturating_add(1)
        };
    }
}

/// Follows `feed`, saying one change per burst, until it ends (`Some`) or `cancel` fires
/// (`None`).
async fn bursts(feed: &mut dyn Feed, outbox: &Outbox, cancel: &CancellationToken) -> Option<()> {
    loop {
        tokio::select! {
            more = feed.next() => if !more {
                return Some(());
            },
            () = cancel.cancelled() => return None,
        }
        let longest = tokio::time::sleep(LONGEST);
        tokio::pin!(longest);
        let ended = loop {
            tokio::select! {
                more = feed.next() => if !more {
                    break true;
                },
                () = tokio::time::sleep(QUIET) => break false,
                () = &mut longest => break false,
                () = cancel.cancelled() => return None,
            }
        };
        // One change waits at most; a full outbox leaves it out, and the next change is said.
        let _ = outbox.event_once(changed());
        if ended {
            return Some(());
        }
    }
}

/// One `inventory.changed`: it carries nothing, what changed is the scan's to find.
fn changed() -> Event {
    Event {
        kind: CHANGED_EVENT.to_owned(),
        at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        task: None,
        data: serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests;
