//! A server's built-in maintenance tasks (spec 040 decision 26): `server.task` runs one now, and
//! answers how it ended. One schedules them and keeps their history; the agent only runs them.
//!
//! - `engine.prune` removes the images nothing on the server needs ([`Workloads::prune`]: the
//!   current release and the rollback set of each workload stay). The agent's own prune above
//!   80 % disk use goes on beside it.
//! - `os.updates_check` asks `apt` which updates are pending, without applying any (H30's
//!   policy applies them): a simulated upgrade over the host's package lists, as of the host's
//!   last `apt update`. A host without `apt` is skipped.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::job::{ServerTaskAsk, ServerTaskReport};

use crate::link::CommandHandler;
use crate::workloads::Workloads;

/// The tasks this agent runs.
pub struct ServerTasks {
    workloads: Arc<Workloads>,
    /// Where the host's root is seen from here (`/`, or `/host` in the container packaging).
    host_root: PathBuf,
}

impl std::fmt::Debug for ServerTasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerTasks")
            .field("host_root", &self.host_root)
            .finish_non_exhaustive()
    }
}

fn report(state: &str, summary: impl Into<String>, tail: Option<String>) -> ServerTaskReport {
    ServerTaskReport {
        state: state.to_owned(),
        summary: summary.into(),
        tail: tail
            .filter(|t| !t.is_empty())
            .map(|t| ever_one_node_proto::run::tail(&t)),
    }
}

/// The pending updates a simulated `apt-get upgrade` lists (its `Inst` lines), and of those the
/// security ones (from a `…-security` suite), by package name.
#[must_use]
pub fn pending_updates(simulated: &str) -> (Vec<String>, Vec<String>) {
    let mut all = Vec::new();
    let mut security = Vec::new();
    for line in simulated.lines() {
        let Some(rest) = line.strip_prefix("Inst ") else {
            continue;
        };
        let Some(name) = rest.split_whitespace().next() else {
            continue;
        };
        all.push(name.to_owned());
        if rest.contains("-security") || rest.contains("Debian-Security") {
            security.push(name.to_owned());
        }
    }
    (all, security)
}

impl ServerTasks {
    /// The tasks of the node whose workloads are `workloads`, its host seen at `host_root`.
    #[must_use]
    pub fn new(workloads: Arc<Workloads>, host_root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            workloads,
            host_root,
        })
    }

    /// Runs the task `task` now.
    pub async fn run(&self, task: &str) -> ServerTaskReport {
        match task {
            "engine.prune" => match self.workloads.prune().await {
                Ok(removed) => report(
                    "succeeded",
                    format!(
                        "removed {} image{}",
                        removed.len(),
                        if removed.len() == 1 { "" } else { "s" }
                    ),
                    Some(removed.join("\n")),
                ),
                Err(e) => report("failed", format!("the engine: {e}"), None),
            },
            "os.updates_check" => self.updates_check().await,
            other => report("failed", format!("no task `{other}` on this server"), None),
        }
    }

    /// `apt-get -s upgrade` over the host's package lists.
    async fn updates_check(&self) -> ServerTaskReport {
        let mut command = tokio::process::Command::new("apt-get");
        if self.host_root != Path::new("/") {
            // The container packaging: the host's lists, its dpkg status and its sources.
            command
                .arg("-o")
                .arg(format!("Dir={}", self.host_root.display()));
        }
        command
            .args(["-s", "-q", "upgrade"])
            .env("LANG", "C")
            .env("LC_ALL", "C");
        let output = match command.output().await {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return report("skipped", "this server has no `apt`", None);
            }
            Err(e) => return report("failed", format!("`apt-get` could not run: {e}"), None),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return report(
                "failed",
                format!(
                    "`apt-get -s upgrade` failed ({}): {}",
                    output.status,
                    stderr.trim().lines().last().unwrap_or("no output")
                ),
                None,
            );
        }
        let (all, security) = pending_updates(&String::from_utf8_lossy(&output.stdout));
        report(
            "succeeded",
            format!(
                "{} update{} pending, {} of them security",
                all.len(),
                if all.len() == 1 { "" } else { "s" },
                security.len()
            ),
            Some(security.join("\n")),
        )
    }
}

/// The handler of `server.task`, under its name, for the node whose workloads are `workloads`
/// and whose host is seen at `host_root`.
#[must_use]
pub fn handlers(
    workloads: &Arc<Workloads>,
    host_root: &Path,
) -> Vec<(&'static str, Arc<dyn CommandHandler>)> {
    vec![(
        ever_one_node_proto::job::SERVER_TASK,
        Arc::new(ServerTaskHandler(ServerTasks::new(
            workloads.clone(),
            host_root.to_path_buf(),
        ))),
    )]
}

/// `server.task`: `{task}`, answered with how it ended.
pub struct ServerTaskHandler(pub Arc<ServerTasks>);

#[async_trait]
impl CommandHandler for ServerTaskHandler {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(ask) = serde_json::from_value::<ServerTaskAsk>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload is a server task");
        };
        let ended = self.0.run(&ask.task).await;
        match serde_json::to_value(&ended) {
            Ok(value) => Outcome::Ok { value },
            Err(e) => Outcome::error(ErrorCode::FAILED, e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use std::sync::Arc;

    use super::{ServerTasks, pending_updates};
    use crate::engine::FakeEngine;
    use crate::workloads::Workloads;

    #[test]
    fn a_simulated_upgrade_lists_its_updates_and_the_security_ones_apart() {
        let simulated = "\
Reading package lists...
Building dependency tree...
The following packages will be upgraded:
  libssl3 openssl tzdata
3 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst libssl3 [3.0.11-1~deb12u1] (3.0.11-1~deb12u2 Debian-Security:12/stable-security [amd64])
Inst openssl [3.0.11-1~deb12u1] (3.0.11-1~deb12u2 Debian-Security:12/stable-security [amd64])
Inst tzdata [2024a-0+deb12u1] (2024b-0+deb12u1 Debian:12.8/stable-updates [all])
Conf libssl3 (3.0.11-1~deb12u2 Debian-Security:12/stable-security [amd64])
Inst curl [7.81.0-1ubuntu1.15] (7.81.0-1ubuntu1.16 Ubuntu:22.04/jammy-security [amd64])";
        let (all, security) = pending_updates(simulated);
        assert_eq!(all, ["libssl3", "openssl", "tzdata", "curl"]);
        assert_eq!(security, ["libssl3", "openssl", "curl"]);
        // Control: nothing pending, nothing listed.
        assert_eq!(
            pending_updates("0 upgraded, 0 newly installed."),
            (Vec::new(), Vec::new())
        );
    }

    #[tokio::test]
    async fn a_prune_says_how_many_images_went_and_an_unknown_task_fails() {
        let engine = Arc::new(FakeEngine::new());
        let workloads = Arc::new(Workloads::new(engine, None));
        let tasks = ServerTasks::new(workloads, "/".into());
        let pruned = tasks.run("engine.prune").await;
        assert_eq!(
            (pruned.state.as_str(), pruned.summary.as_str()),
            ("succeeded", "removed 0 images")
        );
        let unknown = tasks.run("engine.wipe").await;
        assert_eq!(unknown.state, "failed");
        assert!(unknown.summary.contains("engine.wipe"), "{unknown:?}");
    }
}
