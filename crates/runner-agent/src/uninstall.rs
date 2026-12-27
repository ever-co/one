//! `agent.uninstall` (spec 025 / H04 decision 16): the agent removes what it and its installer
//! created ([`crate::artefacts`]) and then itself. It says what it will do first: `dry_run` answers
//! the plan and changes nothing.
//!
//! - **Workloads stay** unless the person chose to delete them (`"workloads": "delete"`):
//!   containers, networks and volumes labelled `ever.managed=true` are listed as staying, and
//!   removed only on that choice (constitution III: uninstalling the agent leaves running
//!   containers running).
//! - **Only what was recorded**, and only where Ever One puts things: host paths under
//!   `/etc/ever-one`, `/var/lib/ever-one`, `/run/ever-one`, the binary `/usr/local/bin/ever-node`
//!   and the unit `ever-one-agent.service`; engine objects named `ever-one-*`. Anything else
//!   in the ledger is left, with the reason.
//! - The agent in a container sees the host read-only: host files are left with the command
//!   that removes them, and so is its named volume (it cannot remove the volume it runs on).
//! - **Itself last**: a host service stops and disables its unit; a container removes itself.
//!   That happens after the answer has gone out.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use serde::Serialize;
use serde_json::{Value, json};

use crate::artefacts::{Artefact, Kind, Ledger};
use crate::edge::firewall::{Firewall as _, HostFirewall, SystemExec};
use crate::link::{CommandHandler, TaskContext};

/// The agent's own container and unit.
pub const AGENT_CONTAINER: &str = "ever-one-agent";
/// See [`AGENT_CONTAINER`].
pub const AGENT_UNIT: &str = "ever-one-agent.service";
/// The label every workload Ever One runs carries.
pub const MANAGED_LABEL: &str = "ever.managed=true";

/// Where Ever One may remove host paths.
const OWNED_PATHS: [&str; 5] = [
    "/etc/ever-one",
    "/var/lib/ever-one",
    "/run/ever-one",
    "/usr/local/bin/ever-node",
    "/etc/systemd/system/ever-one-agent.service",
];

/// How the agent was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A systemd unit running the static binary: the host is writable.
    HostService,
    /// The container packaging: the host is mounted read-only.
    Container,
    /// Neither recorded (an agent run by hand): host paths are left.
    Unknown,
}

impl Mode {
    /// The mode the installer's entries say.
    #[must_use]
    pub fn of(artefacts: &[Artefact]) -> Self {
        if artefacts
            .iter()
            .any(|a| a.kind == Kind::Unit && a.name == AGENT_UNIT)
        {
            Self::HostService
        } else if artefacts
            .iter()
            .any(|a| a.kind == Kind::Container && a.name == AGENT_CONTAINER)
        {
            Self::Container
        } else {
            Self::Unknown
        }
    }
}

/// What a step does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    /// Remove it.
    Remove,
    /// Leave it, saying why.
    Leave,
    /// Stop the agent itself (the last step).
    Stop,
}

/// One step of the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    /// What the step does.
    pub act: Act,
    /// What it acts on.
    pub kind: Kind,
    /// Its name or host path.
    pub name: String,
    /// Why, for a person.
    pub why: String,
}

fn step(act: Act, kind: Kind, name: &str, why: impl Into<String>) -> Step {
    Step {
        act,
        kind,
        name: name.to_owned(),
        why: why.into(),
    }
}

/// Whether `path` is somewhere Ever One puts things (no `..`, under an owned prefix). Host
/// paths are the Linux host's, whatever this build runs on: absolute means a leading `/`.
fn owned_path(path: &str) -> bool {
    let p = Path::new(path);
    path.starts_with('/')
        && !p
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        && OWNED_PATHS
            .iter()
            .any(|prefix| p == Path::new(prefix) || p.starts_with(prefix))
}

/// The step for one recorded artefact (`true`: it goes last, before the agent stops); `None`
/// for the agent's own unit or container, which the final step handles.
fn artefact_step(a: &Artefact, mode: Mode) -> Option<(Step, bool)> {
    let leave = |why: String| Some((step(Act::Leave, a.kind, &a.name, why), false));
    match a.kind {
        Kind::File | Kind::Dir if !owned_path(&a.name) => {
            leave("not a place Ever One removes".into())
        }
        Kind::File | Kind::Dir if mode == Mode::HostService => {
            let why = if a.purpose.is_empty() {
                "the agent's"
            } else {
                a.purpose.as_str()
            };
            // The state directory goes just before the agent stops.
            Some((
                step(Act::Remove, a.kind, &a.name, why),
                a.name.starts_with("/var/lib/ever-one"),
            ))
        }
        Kind::File | Kind::Dir => {
            let why = if mode == Mode::Container {
                "the agent cannot write the host from its container"
            } else {
                "the agent was not installed by Ever One"
            };
            leave(format!("{why}: remove it with `sudo rm -rf {}`", a.name))
        }
        Kind::Unit if a.name == AGENT_UNIT => None,
        Kind::Container if a.name == AGENT_CONTAINER => None,
        Kind::Volume if a.name == AGENT_CONTAINER && mode == Mode::Container => leave(format!(
            "the agent runs on it: remove it with `docker volume rm {}`",
            a.name
        )),
        Kind::Unit | Kind::Container | Kind::Volume | Kind::Network
            if a.name.starts_with("ever-one") =>
        {
            Some((
                step(Act::Remove, a.kind, &a.name, "installed with the agent"),
                false,
            ))
        }
        Kind::Unit | Kind::Container | Kind::Volume | Kind::Network => {
            leave("not a name Ever One removes".into())
        }
        // Their ids are on what the gateway wrote; they go by hand once its containers are gone.
        Kind::User => leave(format!(
            "it owns the app gateway's files: remove it with `sudo userdel {}` once no gateway runs",
            a.name
        )),
        Kind::Group => leave(format!(
            "it owns the edge's sockets: remove it with `sudo groupdel {}` after its user",
            a.name
        )),
        // Closed like the edge closes it: only the rule the agent added.
        Kind::Port => Some((
            step(
                Act::Remove,
                a.kind,
                &a.name,
                "a node port the edge opened in the host firewall",
            ),
            false,
        )),
    }
}

/// The plan: workloads first (removed or left), then the recorded artefacts, then the agent.
#[must_use]
pub fn plan(
    artefacts: &[Artefact],
    workloads: &[(Kind, String)],
    delete_workloads: bool,
    mode: Mode,
) -> Vec<Step> {
    let mut out = Vec::new();
    // Containers before the networks and volumes they use.
    let mut workloads = workloads.to_vec();
    workloads.sort_by_key(|(kind, _)| match kind {
        Kind::Container => 0,
        Kind::Network => 1,
        _ => 2,
    });
    for (kind, name) in &workloads {
        out.push(if delete_workloads {
            step(
                Act::Remove,
                *kind,
                name,
                "a workload; you chose to delete workloads",
            )
        } else {
            step(Act::Leave, *kind, name, "a workload; it keeps running")
        });
    }
    let mut last = Vec::new();
    for a in artefacts {
        match artefact_step(a, mode) {
            Some((s, true)) => last.push(s),
            Some((s, false)) => out.push(s),
            None => {}
        }
    }
    out.extend(last);
    match mode {
        Mode::HostService => out.push(step(
            Act::Stop,
            Kind::Unit,
            AGENT_UNIT,
            "the agent stops and its unit is disabled and removed",
        )),
        Mode::Container => out.push(step(
            Act::Stop,
            Kind::Container,
            AGENT_CONTAINER,
            "the agent's container removes itself",
        )),
        Mode::Unknown => out.push(step(
            Act::Stop,
            Kind::Unit,
            "",
            "the agent was not installed by Ever One: stop its process yourself",
        )),
    }
    out
}

/// What an uninstall touches on the host.
#[async_trait]
pub trait Host: Send + Sync {
    /// The workloads: engine objects labelled `ever.managed=true`.
    async fn workloads(&self) -> Vec<(Kind, String)>;
    /// Removes one thing (a step whose act is `remove` or `stop`).
    async fn remove(&self, kind: Kind, name: &str) -> Result<(), String>;
}

/// `agent.uninstall` (a task): payload `{ "workloads": "keep" | "delete", "dry_run": bool }`.
pub struct Uninstall {
    ledger: Arc<Ledger>,
    host: Arc<dyn Host>,
    /// Waits before the agent stops itself, so its answer reaches One.
    pub stop_after: Duration,
}

impl Uninstall {
    /// The command over `ledger` and `host`.
    #[must_use]
    pub fn new(ledger: Arc<Ledger>, host: Arc<dyn Host>) -> Self {
        Self {
            ledger,
            host,
            stop_after: Duration::from_secs(3),
        }
    }
}

#[async_trait]
impl CommandHandler for Uninstall {
    async fn handle(&self, command: &Command) -> Outcome {
        self.run(command, None).await
    }

    fn is_task(&self) -> bool {
        true
    }

    async fn run_task(&self, command: &Command, task: &TaskContext) -> Outcome {
        self.run(command, Some(task)).await
    }
}

impl Uninstall {
    async fn run(&self, command: &Command, task: Option<&TaskContext>) -> Outcome {
        let delete = match command.payload.get("workloads").and_then(Value::as_str) {
            None | Some("keep") => false,
            Some("delete") => true,
            Some(other) => {
                return Outcome::error(
                    ErrorCode::INVALID,
                    format!("`workloads` is `keep` or `delete`, not `{other}`"),
                );
            }
        };
        let dry_run = command
            .payload
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let artefacts = self.ledger.all();
        let mode = Mode::of(&artefacts);
        let workloads = self.host.workloads().await;
        let steps = plan(&artefacts, &workloads, delete, mode);
        if dry_run {
            return Outcome::Ok {
                value: json!({ "dry_run": true, "mode": format!("{mode:?}"), "plan": steps }),
            };
        }
        let mut done = Vec::new();
        let mut stop = None;
        for (i, s) in steps.iter().enumerate() {
            match s.act {
                Act::Leave => done.push(json!({ "step": i, "result": "left" })),
                Act::Stop => stop = Some(s.clone()),
                Act::Remove => {
                    let result = self.host.remove(s.kind, &s.name).await;
                    done.push(match result {
                        Ok(()) => json!({ "step": i, "result": "removed" }),
                        Err(e) => json!({ "step": i, "result": "failed", "error": e }),
                    });
                }
            }
            if let Some(task) = task {
                task.progress(json!({ "step": i, "of": steps.len() }));
            }
        }
        if let Some(stop) = stop.filter(|s| !s.name.is_empty()) {
            let (host, wait) = (self.host.clone(), self.stop_after);
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                if let Err(e) = host.remove(stop.kind, &stop.name).await {
                    tracing::error!(error = %e, "uninstall: the agent could not stop itself");
                }
            });
        }
        Outcome::Ok {
            value: json!({ "dry_run": false, "mode": format!("{mode:?}"), "plan": steps, "done": done }),
        }
    }
}

/// The real host: files under the host's root, the engine's API on its socket, `systemctl`.
pub struct SystemHost {
    root: PathBuf,
    engine: PathBuf,
}

impl SystemHost {
    /// The host whose root is mounted at `root`, its engine at `engine`.
    #[must_use]
    pub fn new(root: &Path, engine: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            engine: engine.to_path_buf(),
        }
    }

    fn host_path(&self, name: &str) -> PathBuf {
        self.root.join(name.trim_start_matches('/'))
    }
}

/// One engine API call: the status and the body.
#[cfg(target_os = "linux")]
async fn engine_call(socket: &Path, method: &str, path: &str) -> Option<(u16, String)> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let ask = async {
        let mut stream = tokio::net::UnixStream::connect(socket).await.ok()?;
        let request =
            format!("{method} {path} HTTP/1.0\r\nHost: engine\r\nContent-Length: 0\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut answer = Vec::new();
        stream.take(4 << 20).read_to_end(&mut answer).await.ok()?;
        Some(answer)
    };
    let answer = tokio::time::timeout(Duration::from_secs(30), ask)
        .await
        .ok()??;
    let text = String::from_utf8_lossy(&answer).into_owned();
    let status = text.split_whitespace().nth(1)?.parse().ok()?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    Some((status, body))
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unused_async, reason = "the same signature as the Linux call")]
async fn engine_call(_socket: &Path, _method: &str, _path: &str) -> Option<(u16, String)> {
    None
}

/// `filters={"label":["ever.managed=true"]}`, URL-encoded.
const MANAGED_FILTER: &str = "filters=%7B%22label%22%3A%5B%22ever.managed%3Dtrue%22%5D%7D";

#[async_trait]
impl Host for SystemHost {
    async fn workloads(&self) -> Vec<(Kind, String)> {
        let mut out = Vec::new();
        let list = |path: String| async move {
            engine_call(&self.engine, "GET", &path)
                .await
                .filter(|(status, _)| *status == 200)
                .and_then(|(_, body)| serde_json::from_str::<Value>(&body).ok())
        };
        if let Some(Value::Array(items)) =
            list(format!("/containers/json?all=1&{MANAGED_FILTER}")).await
        {
            for c in items {
                if let Some(name) = c["Names"][0].as_str() {
                    out.push((Kind::Container, name.trim_start_matches('/').to_owned()));
                }
            }
        }
        if let Some(Value::Array(items)) = list(format!("/networks?{MANAGED_FILTER}")).await {
            for n in items {
                if let Some(name) = n["Name"].as_str() {
                    out.push((Kind::Network, name.to_owned()));
                }
            }
        }
        if let Some(items) = list(format!("/volumes?{MANAGED_FILTER}")).await {
            for v in items["Volumes"].as_array().into_iter().flatten() {
                if let Some(name) = v["Name"].as_str() {
                    out.push((Kind::Volume, name.to_owned()));
                }
            }
        }
        out
    }

    async fn remove(&self, kind: Kind, name: &str) -> Result<(), String> {
        let engine = |method: &'static str, path: String| async move {
            match engine_call(&self.engine, method, &path).await {
                Some((status, _)) if (200..300).contains(&status) || status == 404 => Ok(()),
                Some((status, body)) => {
                    Err(format!("the engine answered {status}: {}", body.trim()))
                }
                None => Err("the engine did not answer".into()),
            }
        };
        match kind {
            Kind::File => match std::fs::remove_file(self.host_path(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            },
            Kind::Dir => match std::fs::remove_dir_all(self.host_path(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            },
            Kind::Container => engine("DELETE", format!("/containers/{name}?force=1")).await,
            Kind::Volume => engine("DELETE", format!("/volumes/{name}")).await,
            Kind::Network => engine("DELETE", format!("/networks/{name}")).await,
            Kind::Unit => {
                let unit_file = self.host_path(&format!("/etc/systemd/system/{name}"));
                // The service manager is this host's only when the host's root is `/` (never a
                // mounted or test root): elsewhere only the unit file goes.
                if self.root != Path::new("/") {
                    let _ = std::fs::remove_file(unit_file);
                    return Ok(());
                }
                // Disabled while its file still exists (so its enablement links go), then the
                // file, then a reload; stopping is last, because it stops this very process.
                let disabled = systemctl(&["disable", name]).await;
                let _ = std::fs::remove_file(unit_file);
                let _ = systemctl(&["daemon-reload"]).await;
                let stopped = systemctl(&["stop", name]).await;
                disabled.and(stopped)
            }
            Kind::Port => {
                let port: crate::edge::firewall::Port = name.parse()?;
                // The firewall is this host's only when the host's root is `/`, as for units.
                if self.root != Path::new("/") {
                    return Ok(());
                }
                HostFirewall::new(Arc::new(SystemExec)).close(port).await
            }
            // The plan leaves them (see `artefact_step`).
            Kind::User | Kind::Group => Err("a host account is removed by hand".into()),
        }
    }
}

/// Runs `systemctl` with `args`.
async fn systemctl(args: &[&str]) -> Result<(), String> {
    let status = tokio::process::Command::new("systemctl")
        .args(args)
        .status()
        .await
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("systemctl {}: {status}", args.join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_node_proto::command::{Command, Outcome};
    use serde_json::json;

    use super::{Act, Host, Mode, Uninstall, plan};
    use crate::artefacts::{Artefact, Kind, Ledger, MANIFEST};
    use crate::link::CommandHandler as _;

    fn a(kind: Kind, name: &str) -> Artefact {
        Artefact {
            kind,
            name: name.into(),
            purpose: String::new(),
        }
    }

    /// Spec 088 decision 8: the gateway's user and the edge's group are left, with the commands
    /// that remove them by hand; an installer line of a kind this agent does not know is skipped.
    #[test]
    fn the_gateways_accounts_are_left_with_how_to_remove_them() {
        let root = std::env::temp_dir().join(format!("ever-one-accounts-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(root.join("etc/ever-one")).unwrap();
        std::fs::write(
            root.join(MANIFEST),
            "unit ever-one-agent.service\nuser ever-app-gateway\ngroup ever-edge\nsecret x\n",
        )
        .unwrap();
        let ledger = Ledger::at(None, &root);
        let artefacts = ledger.all();
        assert_eq!(artefacts.len(), 3, "{artefacts:?}");
        let steps = plan(&artefacts, &[], false, Mode::HostService);
        let left: Vec<(&str, &str)> = steps
            .iter()
            .filter(|s| s.act == Act::Leave)
            .map(|s| (s.name.as_str(), s.why.as_str()))
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(
            left[0].0 == "ever-app-gateway" && left[0].1.contains("sudo userdel ever-app-gateway")
        );
        assert!(left[1].0 == "ever-edge" && left[1].1.contains("sudo groupdel ever-edge"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_plan_keeps_workloads_unless_told_and_removes_only_what_ever_one_owns() {
        let artefacts = [
            a(Kind::Unit, "ever-one-agent.service"),
            a(Kind::File, "/usr/local/bin/ever-node"),
            a(Kind::Dir, "/var/lib/ever-one"),
            a(Kind::Dir, "/etc/ever-one"),
            a(Kind::Dir, "/etc/ssh"),
            a(Kind::File, "/etc/ever-one/../passwd"),
            a(Kind::Volume, "someone-elses"),
            a(Kind::Port, "15432/tcp"),
        ];
        let workloads = [
            (Kind::Volume, "db-data".to_owned()),
            (Kind::Container, "web".to_owned()),
        ];
        let keep = plan(&artefacts, &workloads, false, Mode::HostService);
        let acts: Vec<(Act, &str)> = keep.iter().map(|s| (s.act, s.name.as_str())).collect();
        assert_eq!(
            acts,
            [
                (Act::Leave, "web"),
                (Act::Leave, "db-data"),
                (Act::Remove, "/usr/local/bin/ever-node"),
                (Act::Remove, "/etc/ever-one"),
                (Act::Leave, "/etc/ssh"),
                (Act::Leave, "/etc/ever-one/../passwd"),
                (Act::Leave, "someone-elses"),
                (Act::Remove, "15432/tcp"),
                (Act::Remove, "/var/lib/ever-one"),
                (Act::Stop, "ever-one-agent.service"),
            ]
        );
        // Deleting workloads removes them, containers first; the rest is the same.
        let delete = plan(&artefacts, &workloads, true, Mode::HostService);
        assert_eq!(
            (delete[0].act, delete[0].name.as_str()),
            (Act::Remove, "web")
        );
        assert_eq!(
            (delete[1].act, delete[1].name.as_str()),
            (Act::Remove, "db-data")
        );
        // In the container packaging host files and the agent's own volume are left, with how.
        let container = plan(
            &[
                a(Kind::Container, "ever-one-agent"),
                a(Kind::Volume, "ever-one-agent"),
                a(Kind::Dir, "/etc/ever-one"),
            ],
            &[],
            false,
            Mode::Container,
        );
        assert_eq!(container[0].act, Act::Leave);
        assert!(
            container[0].why.contains("docker volume rm ever-one-agent"),
            "{container:?}"
        );
        assert!(
            container[1].why.contains("rm -rf /etc/ever-one"),
            "{container:?}"
        );
        assert_eq!(
            (container[2].act, container[2].name.as_str()),
            (Act::Stop, "ever-one-agent")
        );
    }

    #[derive(Default)]
    struct FakeHost {
        removed: Mutex<Vec<(Kind, String)>>,
    }

    #[async_trait]
    impl Host for FakeHost {
        async fn workloads(&self) -> Vec<(Kind, String)> {
            vec![(Kind::Container, "web".into())]
        }

        async fn remove(&self, kind: Kind, name: &str) -> Result<(), String> {
            self.removed.lock().unwrap().push((kind, name.to_owned()));
            Ok(())
        }
    }

    fn command(payload: serde_json::Value) -> Command {
        Command {
            id: "cmd_1".into(),
            key: "k1".into(),
            name: "agent.uninstall".into(),
            payload,
            expires_at_ms: None,
            principal: Some("acc_1".into()),
            plan: None,
            sig: None,
        }
    }

    /// A-H04-11: "keep workloads" leaves the workload and removes only agent artefacts; a dry run
    /// changes nothing; the agent stops itself after answering.
    #[tokio::test]
    async fn an_uninstall_says_its_plan_then_removes_the_agent_and_keeps_workloads() {
        let root = std::env::temp_dir().join(format!("ever-one-uninstall-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(root.join("etc/ever-one")).unwrap();
        std::fs::write(
            root.join(MANIFEST),
            "unit ever-one-agent.service\nfile /usr/local/bin/ever-node\ndir /etc/ever-one\n",
        )
        .unwrap();
        let ledger = Arc::new(Ledger::at(Some(&root.join("var/lib/ever-one")), &root));
        ledger.record(Kind::Dir, "/var/lib/ever-one", "the agent's state");
        let host = Arc::new(FakeHost::default());
        let mut uninstall = Uninstall::new(ledger, host.clone());
        uninstall.stop_after = Duration::from_millis(10);

        let dry = uninstall.handle(&command(json!({ "dry_run": true }))).await;
        let Outcome::Ok { value } = dry else {
            panic!("a plan");
        };
        assert_eq!(value["plan"].as_array().unwrap().len(), 5, "{value}");
        assert!(
            host.removed.lock().unwrap().is_empty(),
            "a dry run changes nothing"
        );

        let done = uninstall
            .handle(&command(json!({ "workloads": "keep" })))
            .await;
        assert!(matches!(done, Outcome::Ok { .. }), "{done:?}");
        // The agent stops itself in the background, after `stop_after`: wait for its unit's own
        // removal, not for a count another plan step would reach first; a fixed sleep is not enough
        // on a loaded machine. A minute at most.
        let unit_removed = || {
            host.removed
                .lock()
                .unwrap()
                .iter()
                .any(|(kind, _)| *kind == Kind::Unit)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
        while !unit_removed() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let removed = host.removed.lock().unwrap().clone();
        assert_eq!(
            removed,
            [
                (Kind::File, "/usr/local/bin/ever-node".to_owned()),
                (Kind::Dir, "/etc/ever-one".to_owned()),
                (Kind::Dir, "/var/lib/ever-one".to_owned()),
                (Kind::Unit, "ever-one-agent.service".to_owned()),
            ],
            "the workload `web` stays"
        );
        // Known-good control: deleting workloads removes `web` too.
        let deleting = uninstall
            .handle(&command(json!({ "workloads": "delete" })))
            .await;
        assert!(matches!(deleting, Outcome::Ok { .. }));
        assert!(
            host.removed
                .lock()
                .unwrap()
                .contains(&(Kind::Container, "web".into()))
        );
        let bad = uninstall
            .handle(&command(json!({ "workloads": "some" })))
            .await;
        assert!(matches!(bad, Outcome::Error { .. }));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
