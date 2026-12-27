//! The node agent's `build.*` commands (decision 6): what `builder-node` sends over H04's link and
//! what the agent's `build` module answers. The names sit under the `build.` prefix H04 reserved
//! for this spec (`ever_one_node_proto::command::EXTENSIONS`).
//!
//! On the node, a build is two containers: the node's one `ever-buildkitd` (the engine, pinned by
//! digest, its state on a labelled volume) and a short-lived `ever-build-<id>` **client** that
//! reads the job, checks the source out and drives `buildctl` over buildkitd's socket. The client
//! never sees the container engine's socket. It reports by printing one [`BuildEvent`] as JSON
//! per line on its standard output ([`client_line`]); anything else it prints is a log line.
//!
//! **No command carries a secret** (H04 decision 12): `build.run` names the build and a
//! one-time lease, and the agent asks One for the job itself ([`JOB`], over its own authenticated
//! link). One answers only the server the build was placed on, until the build has started, for at
//! most [`LEASE_TTL_SECS`]. The agent writes the job where only the client reads it.
//!
//! Events are read by cursor ([`EVENTS`]), as the executor contract reads them: the build program
//! keeps the cursor and resumes after a restart of either side.

use ever_one_core::WorkspaceId;
use serde::{Deserialize, Serialize};

use crate::{BuildEvent, BuildJob, LogStream, PruneScope};

/// `build.run`: start a build on this node, once per build id (payload [`RunBuild`], answer
/// [`Started`]). Asking again for a build the node knows answers the same and starts nothing.
pub const RUN: &str = "build.run";
/// `build.events`: a build's events after a cursor (payload [`EventsAsk`], answer
/// [`crate::EventPage`]).
pub const EVENTS: &str = "build.events";
/// `build.cancel`: stop a build and nothing else (payload [`BuildRef`], answer `{}`). Cancelling
/// an ended build changes nothing.
pub const CANCEL: &str = "build.cancel";
/// `build.prune`: free build cache (payload [`PruneAsk`], answer [`crate::PruneReport`]).
pub const PRUNE: &str = "build.prune";

/// Every `build.*` command, in the order an agent advertises them.
pub const COMMANDS: [&str; 4] = [RUN, EVENTS, CANCEL, PRUNE];

/// The agent's ask for a build's job (payload [`JobAsk`], answer [`JobAnswer`]).
pub const JOB: &str = "build.job";
/// How long One keeps a build's job for its node to ask for.
pub const LEASE_TTL_SECS: u64 = 15 * 60;

/// The most events one [`EVENTS`] answer carries.
pub const PAGE_EVENTS: usize = 500;
/// The most bytes of log text one [`EVENTS`] answer carries (the link's frames are at most
/// 1 MiB encoded).
pub const PAGE_BYTES: usize = 256 * 1024;
/// The longest log line kept; a longer one is cut, with a marker.
pub const LINE_MAX: usize = 8 * 1024;

/// The fact key a node reports its build capability under (`Facts::extra`), in the shape of the
/// target capability `build` (H03 decision 7a).
pub const FACT: &str = "build";
/// The node label that makes a node a **builder node** (decision 2a): builds of any resource of
/// the workspace run there. A node without it runs only the builds of resources placed on it,
/// under `builds.placement: target-fallback`.
pub const BUILDER_LABEL: (&str, &str) = ("ever.role", "builder");
/// The node label that lets a builder node run **untrusted** builds (spec 033 / H12 decision 11):
/// a node the workspace keeps for them, isolated from its other builds. Without it, an untrusted
/// build (a fork's pull request preview) never runs on the node.
pub const UNTRUSTED_BUILDS_LABEL: (&str, &str) = ("ever.untrusted-builds", "true");

/// `build.run`'s payload: what the node needs before it has the job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBuild {
    /// The build (the job's id).
    pub build_id: String,
    /// Its workspace.
    pub workspace: WorkspaceId,
    /// The build's timeout (the job's), seconds.
    pub timeout_secs: u32,
    /// The one-time lease the agent asks for the job with ([`JOB`]).
    pub lease: String,
    /// The client image (`ever-one-builder`), by digest.
    pub client_image: String,
    /// The node's buildkitd.
    pub buildkit: Buildkit,
    /// The build runs on a workload node, capped (decision 2's fallback: buildkitd gets half the
    /// node's CPUs and memory, at least 1 GiB).
    #[serde(default)]
    pub capped: bool,
}

/// The node's buildkitd, as One wants it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Buildkit {
    /// The image, by digest.
    pub image: String,
}

/// `build.run`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    /// The build, as the node knows it (the job's build id).
    pub build_id: String,
    /// The node knew the build already: nothing new started.
    #[serde(default)]
    pub replay: bool,
}

/// The `build.job` ask's payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAsk {
    /// The build.
    pub build_id: String,
    /// The lease `build.run` carried.
    pub lease: String,
}

/// The `build.job` ask's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAnswer {
    /// The job, with its credentials and secrets.
    pub job: BuildJob,
}

/// `build.events`' payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsAsk {
    /// The build.
    pub build_id: String,
    /// The cursor: events after this sequence number (0 for all).
    #[serde(default)]
    pub after: u64,
}

/// `build.cancel`'s payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRef {
    /// The build.
    pub build_id: String,
}

/// `build.prune`'s payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneAsk {
    /// What to free.
    pub scope: PruneScope,
    /// The client image the prune runs in, by digest.
    pub client_image: String,
    /// The node's buildkitd.
    pub buildkit: Buildkit,
}

/// Whether `image` names a digest (`…@sha256:<64 hex>`): the only images a node runs for builds.
#[must_use]
pub fn pinned(image: &str) -> bool {
    image.rsplit_once("@sha256:").is_some_and(|(name, hex)| {
        !name.is_empty() && hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// What one line of the client's output says: an event when the line is one as JSON, else a log
/// line of `stream` (cut at [`LINE_MAX`]).
#[must_use]
pub fn client_line(line: &str, stream: LogStream) -> BuildEvent {
    if line.starts_with('{')
        && let Ok(event) = serde_json::from_str::<BuildEvent>(line)
    {
        return event;
    }
    BuildEvent::Log {
        stream,
        line: cut(line),
    }
}

/// `line` cut at [`LINE_MAX`] bytes on a character boundary, with a marker.
#[must_use]
pub fn cut(line: &str) -> String {
    if line.len() <= LINE_MAX {
        return line.to_owned();
    }
    let mut end = LINE_MAX;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [line cut at {LINE_MAX} bytes]", &line[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Outcome, StepStatus};

    #[test]
    fn a_line_is_an_event_or_a_log_line() {
        let step = r#"{"type":"step","id":"s1","name":"RUN make","status":"started"}"#;
        assert_eq!(
            client_line(step, LogStream::Stdout),
            BuildEvent::Step {
                id: "s1".into(),
                name: "RUN make".into(),
                status: StepStatus::Started,
                duration_ms: None,
            }
        );
        let done = r#"{"type":"finished","outcome":{"status":"canceled"}}"#;
        assert_eq!(
            client_line(done, LogStream::Stdout),
            BuildEvent::Finished {
                outcome: Outcome::Canceled
            }
        );
        for plain in ["#5 [2/3] RUN make", r#"{"not":"an event"}"#, "{"] {
            assert_eq!(
                client_line(plain, LogStream::Stderr),
                BuildEvent::Log {
                    stream: LogStream::Stderr,
                    line: plain.into(),
                }
            );
        }
    }

    #[test]
    fn long_lines_are_cut_on_a_character() {
        let long = "é".repeat(LINE_MAX);
        let BuildEvent::Log { line, .. } = client_line(&long, LogStream::Stdout) else {
            panic!("a log line");
        };
        assert!(line.ends_with(&format!("[line cut at {LINE_MAX} bytes]")));
        assert!(line.len() < LINE_MAX + 40);
        assert_eq!(cut("short"), "short");
    }

    #[test]
    fn only_images_by_digest_are_pinned() {
        let hex = "a".repeat(64);
        assert!(pinned(&format!("moby/buildkit:v0.27.1@sha256:{hex}")));
        assert!(pinned(&format!("ghcr.io/x/y@sha256:{hex}")));
        assert!(!pinned("moby/buildkit:v0.27.1"));
        assert!(!pinned(&format!("@sha256:{hex}")));
        assert!(!pinned("x@sha256:abc"));
        assert!(!pinned(&format!("x@sha256:{}", "g".repeat(64))));
    }

    #[test]
    fn the_names_are_build_commands() {
        assert!(COMMANDS.iter().all(|c| c.starts_with("build.")));
        let ask: EventsAsk = serde_json::from_str(r#"{"build_id":"bld_1"}"#).unwrap();
        assert_eq!(ask.after, 0);
    }
}
