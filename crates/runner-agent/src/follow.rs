//! Ships what the node's workloads write to One (spec 037 / H16): every [`FOLLOW_EVERY`] the agent
//! reads each managed container's new output from the engine, labels each line with the container's
//! workload (scope, process, replica, release) and queues it on the outbox's log lane, which cuts a
//! line at 8 KiB and drops the oldest batch when One does not keep up. One keeps a line only for a
//! resource placed on this node (the target-node sink), so a label a container carries cannot file
//! lines under another workspace.
//!
//! - Where each container was read up to is kept in memory, per container: an agent that
//!   restarts ships from its start, not what was written while it was down.
//! - A container that appears while the agent runs is shipped from its first line.
//! - At most [`PER_POLL`] lines of one container are read a poll (the newest): a container
//!   that writes more than that in [`FOLLOW_EVERY`] loses the rest here, as One's per-workspace
//!   rate would drop them anyway.
//! - Nothing is read while the node's policy says not to send logs; when it says so again,
//!   shipping starts from then.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ever_one_node_proto::frame::{LineWorkload, LogLine, Stream};
use ever_one_node_proto::runtime::{
    LABEL_ENVIRONMENT, LABEL_PROCESS, LABEL_RELEASE, LABEL_REPLICA, LABEL_RESOURCE, MANAGED,
    scope_key,
};
use tokio_util::sync::CancellationToken;

use crate::engine::{Container, Engine, EngineError};

/// How often the output is read.
pub const FOLLOW_EVERY: Duration = Duration::from_secs(2);

/// The most lines of one container read a poll.
pub const PER_POLL: u32 = 1_000;

/// Where one container's output was read up to: the last line's time and how many lines of
/// that same nanosecond were shipped (the engine reads from a whole second on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    at_ns: u64,
    same: usize,
}

/// What the follower remembers between polls.
#[derive(Debug, Default)]
pub struct Follower {
    /// Lines before this are not shipped, for the containers there at the first poll.
    from_ns: u64,
    first_done: bool,
    marks: BTreeMap<String, Mark>,
}

impl Follower {
    /// A follower that ships lines written from `from_ns` (nanoseconds since the epoch) on.
    #[must_use]
    pub fn starting_at(from_ns: u64) -> Self {
        Self {
            from_ns,
            first_done: false,
            marks: BTreeMap::new(),
        }
    }

    /// Forgets every container and ships from `from_ns` on (logs were turned back on).
    pub fn restart(&mut self, from_ns: u64) {
        *self = Self::starting_at(from_ns);
    }

    /// Reads every managed container's new lines, labelled, oldest first per container.
    ///
    /// # Errors
    /// The engine's, for the list of containers; a container whose output cannot be read is
    /// skipped this poll.
    pub async fn poll(&mut self, engine: &dyn Engine) -> Result<Vec<LogLine>, EngineError> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for c in engine.containers().await? {
            let Some(workload) = workload_of(&c) else {
                continue;
            };
            seen.insert(c.id.clone());
            let mark = self.marks.get(&c.id).copied().or_else(|| {
                (!self.first_done).then_some(Mark {
                    at_ns: self.from_ns,
                    same: 0,
                })
            });
            let since_s = mark.map(|m| m.at_ns / 1_000_000_000);
            let lines = match engine.logs(&c.id, since_s, Some(PER_POLL)).await {
                Ok(lines) => lines,
                Err(e) => {
                    tracing::debug!(container = %c.name, error = %e, "follow: the output could not be read");
                    continue;
                }
            };
            let mut next = mark;
            let mut same_seen = 0;
            let mut last_ns = None;
            for line in lines {
                // Lines of one nanosecond are told apart by their order.
                same_seen = if last_ns == Some(line.at_ns) {
                    same_seen + 1
                } else {
                    0
                };
                last_ns = Some(line.at_ns);
                let shipped = mark.is_some_and(|m| {
                    line.at_ns < m.at_ns || (line.at_ns == m.at_ns && same_seen < m.same)
                });
                if shipped {
                    continue;
                }
                next = Some(Mark {
                    at_ns: line.at_ns,
                    same: same_seen + 1,
                });
                out.push(LogLine {
                    at_ms: line.at_ns / 1_000_000,
                    source: c.name.clone(),
                    stream: if line.stderr {
                        Stream::Stderr
                    } else {
                        Stream::Stdout
                    },
                    text: line.text,
                    workload: Some(workload.clone()),
                });
            }
            if let Some(next) = next {
                self.marks.insert(c.id.clone(), next);
            }
        }
        // A container that is gone is not read again.
        self.marks.retain(|id, _| seen.contains(id));
        self.first_done = true;
        Ok(out)
    }
}

/// The workload `c` runs for, when One manages it.
fn workload_of(c: &Container) -> Option<LineWorkload> {
    if c.labels.get(MANAGED).is_none_or(|v| v != "true") {
        return None;
    }
    let environment = c.labels.get(LABEL_ENVIRONMENT)?;
    let resource = c.labels.get(LABEL_RESOURCE)?;
    Some(LineWorkload {
        scope: scope_key(environment, resource),
        process: c.labels.get(LABEL_PROCESS).cloned().unwrap_or_default(),
        replica: c
            .labels
            .get(LABEL_REPLICA)
            .and_then(|r| r.parse().ok())
            .unwrap_or(0),
        release: c.labels.get(LABEL_RELEASE).cloned(),
    })
}

/// Nanoseconds since the epoch, now.
fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Reads and ships every [`FOLLOW_EVERY`] until `cancel`, while `policy` says to send logs.
pub async fn follow_loop(
    engine: Arc<dyn Engine>,
    outbox: Arc<crate::link::Outbox>,
    policy: Arc<crate::policy::Policy>,
    cancel: CancellationToken,
) {
    let mut follower = Follower::starting_at(now_ns());
    let mut on = true;
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(FOLLOW_EVERY) => {}
        }
        if !policy.current().logs {
            on = false;
            continue;
        }
        if !on {
            follower.restart(now_ns());
            on = true;
        }
        match follower.poll(engine.as_ref()).await {
            Ok(lines) => outbox.logs(lines),
            Err(e) => tracing::debug!(error = %e, "follow: the containers could not be listed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Follower, PER_POLL};
    use crate::engine::FakeEngine;

    const BASE: u64 = 1_700_000_000_000_000_000;

    fn workload(engine: &FakeEngine, name: &str, resource: &str, replica: &str) {
        engine.add_foreign(
            name,
            &[
                ("ever.managed", "true"),
                ("ever.environment", "env_1"),
                ("ever.resource", resource),
                ("ever.process", "web"),
                ("ever.replica", replica),
                ("ever.release", "rel_1"),
            ],
        );
    }

    fn texts(lines: &[ever_one_node_proto::frame::LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[tokio::test]
    async fn each_line_is_shipped_once_with_its_workload() {
        let engine = FakeEngine::new();
        workload(&engine, "one-res_a-web-0", "res_a", "0");
        engine.add_foreign("mine", &[]);
        engine.write_log("one-res_a-web-0", "before the agent", false);
        engine.write_log("mine", "not One's", false);
        // The agent started after the first line: that line stays on the node.
        let mut f = Follower::starting_at(BASE + 1_500);
        engine.write_log("one-res_a-web-0", "GET /", false);
        engine.write_log("one-res_a-web-0", "oops", true);
        let first = f.poll(&engine).await.unwrap();
        assert_eq!(texts(&first), ["GET /", "oops"]);
        let w = first[0].workload.as_ref().unwrap();
        assert_eq!(
            (w.scope.as_str(), w.process.as_str(), w.replica),
            ("env_1/res_a", "web", 0)
        );
        assert_eq!(w.release.as_deref(), Some("rel_1"));
        assert_eq!(first[0].source, "one-res_a-web-0");
        assert_eq!(first[1].stream, ever_one_node_proto::frame::Stream::Stderr);
        assert!(f.poll(&engine).await.unwrap().is_empty(), "nothing twice");
        engine.write_log("one-res_a-web-0", "GET /health", false);
        assert_eq!(texts(&f.poll(&engine).await.unwrap()), ["GET /health"]);
    }

    #[tokio::test]
    async fn a_container_that_appears_later_ships_from_its_first_line() {
        let engine = FakeEngine::new();
        let mut f = Follower::starting_at(u64::MAX);
        assert_eq!(
            f.poll(&engine).await.unwrap(),
            [] as [ever_one_node_proto::frame::LogLine; 0]
        );
        workload(&engine, "one-res_b-web-1", "res_b", "1");
        engine.write_log("one-res_b-web-1", "booting", false);
        let lines = f.poll(&engine).await.unwrap();
        assert_eq!(texts(&lines), ["booting"]);
        assert_eq!(lines[0].workload.as_ref().unwrap().replica, 1);
    }

    #[tokio::test]
    async fn a_poll_reads_at_most_the_newest_lines_and_a_restart_starts_over() {
        let engine = FakeEngine::new();
        let mut f = Follower::starting_at(0);
        workload(&engine, "one-res_c-web-0", "res_c", "0");
        for n in 0..=PER_POLL {
            engine.write_log("one-res_c-web-0", &n.to_string(), false);
        }
        let lines = f.poll(&engine).await.unwrap();
        assert_eq!(lines.len(), PER_POLL as usize);
        assert_eq!(lines[0].text, "1", "the oldest line is the one left out");
        f.restart(u64::MAX);
        engine.write_log("one-res_c-web-0", "while off", false);
        assert_eq!(
            f.poll(&engine).await.unwrap(),
            [] as [ever_one_node_proto::frame::LogLine; 0]
        );
    }
}
