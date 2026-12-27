//! A check's run at each of its vantage points (spec 037 / H16 decision 30).
//!
//! - **One** (`one`) runs it in place through `crates/outbound::probe` at One's reach (public
//!   addresses only; `localhost` on a loopback installation), with the check's sealed headers.
//! - **A node** (a node target of the workspace) runs it through its agent's `probe.run`, at the
//!   workspace's own network. The payload never carries a secret, so a check with headers never
//!   runs at a node (the API refuses it). A node that is not linked to this replica, or whose
//!   agent does not know the command, does not vote; its result says why.
//! - A heartbeat runs at One only: it reads the time of the last beat.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::{IdempotencyKey, TargetDirectory, TargetKind};
pub use ever_one_outbound::probe::Outcome;
use ever_one_outbound::probe::Reach;
use time::OffsetDateTime;

use super::check::{Check, Kind, ONE};

/// The node command a check runs as.
pub const PROBE_RUN: &str = ever_one_node_proto::command::PROBE_RUN;

/// What a run needs besides its check.
#[derive(Clone)]
pub struct Probe {
    /// The installation answers on loopback (development and tests reach `localhost`).
    pub loopback: bool,
    /// What opens an http check's headers.
    pub sealer: Option<Arc<ever_one_crypto::Sealer>>,
    /// The workspace's node targets and their links (none in a test that runs at One only).
    pub nodes: Option<TargetDirectory>,
}

/// The authenticated data an http check's headers are sealed under.
#[must_use]
pub fn aad(check: &str) -> String {
    format!("observe-uptime:{check}")
}

/// A vantage point's answer: its outcome, or why it gave none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// It ran the check.
    Ran(Outcome),
    /// It did not vote.
    Silent(String),
}

impl Probe {
    /// Runs `check` once at `vantage` at `now`.
    pub async fn at(&self, check: &Check, vantage: &str, now: OffsetDateTime) -> Answer {
        if vantage == ONE {
            return Answer::Ran(self.run(check, now).await);
        }
        self.at_node(check, vantage).await
    }

    /// Runs `check` once at One at `now`.
    pub async fn run(&self, check: &Check, now: OffsetDateTime) -> Outcome {
        let timeout = Duration::from_secs(u64::from(check.timeout_s.max(1)));
        let started = Instant::now();
        match &check.kind {
            Kind::Heartbeat => heartbeat(check, now, started),
            Kind::Probe(target) => match self.headers(check) {
                Ok(headers) => {
                    let reach = Reach::Public {
                        loopback: self.loopback,
                    };
                    ever_one_outbound::probe::run(target, &headers, reach, timeout).await
                }
                Err(e) => Outcome::failed(started, e),
            },
        }
    }

    async fn at_node(&self, check: &Check, node: &str) -> Answer {
        let Kind::Probe(target) = &check.kind else {
            return Answer::Silent("a heartbeat runs at One only".into());
        };
        if check.sealed.is_some() {
            return Answer::Silent("a check with headers runs at One only".into());
        }
        let Some(directory) = &self.nodes else {
            return Answer::Silent("no node is reachable from here".into());
        };
        let workspace = check.workspace.parse::<WorkspaceId>().ok();
        match directory.resolve(node).await {
            Ok(Some(row)) if row.workspace == workspace && row.kind == TargetKind::Node => {}
            Ok(_) => return Answer::Silent("not one of the workspace's nodes".into()),
            Err(e) => {
                tracing::warn!(error = %e, "observe: the target directory could not be read");
                return Answer::Silent("the node could not be looked up".into());
            }
        }
        let link = match directory.link(node).await {
            Ok(Some(link)) if link.connected() => link,
            Ok(_) => return Answer::Silent("the node's agent is not connected here".into()),
            Err(e) => {
                tracing::warn!(error = %e, "observe: a node's link could not be read");
                return Answer::Silent("the node's link could not be read".into());
            }
        };
        let payload = serde_json::json!({ "check": target, "timeout_s": check.timeout_s });
        let key = IdempotencyKey::derived(&format!(
            "uptime:{}:{}:{}",
            check.id,
            node,
            ulid::Ulid::new()
        ));
        match link.call(PROBE_RUN, payload, key).await {
            Ok(value) => serde_json::from_value(value).map_or_else(
                |_| Answer::Silent("the node's answer does not read".into()),
                Answer::Ran,
            ),
            Err(e) => Answer::Silent(format!("the node did not run it: {e}")),
        }
    }

    fn headers(&self, check: &Check) -> Result<BTreeMap<String, String>, String> {
        let Some(sealed) = &check.sealed else {
            return Ok(BTreeMap::new());
        };
        let opener = self
            .sealer
            .as_ref()
            .ok_or("the headers cannot be opened on this installation")?;
        let text = opener
            .open_str(sealed, &aad(&check.id))
            .map_err(|_| "the headers cannot be opened")?;
        serde_json::from_str(&text).map_err(|_| "the headers do not read".to_owned())
    }
}

/// A heartbeat check passes while its last beat (or, before the first, its making) is within its
/// interval plus its timeout.
fn heartbeat(check: &Check, now: OffsetDateTime, started: Instant) -> Outcome {
    let since = check.last_beat_at.unwrap_or(check.created_at);
    let allowed = time::Duration::seconds(i64::from(check.interval_s + check.timeout_s));
    if now - since <= allowed {
        Outcome::passed(started)
    } else if check.last_beat_at.is_none() {
        Outcome::failed(started, "no heartbeat yet")
    } else {
        Outcome::failed(
            started,
            format!("no heartbeat for {} s", (now - since).whole_seconds()),
        )
    }
}

#[cfg(test)]
mod tests;
