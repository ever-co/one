//! The host firewall for the edge's node ports (spec 027 / H06 decision 16).
//!
//! A layer-4 route listens on a node port on the host's network, which a host firewall closes
//! by default. After each edge state is served, [`Ports::sync`] opens exactly the node ports the
//! state holds, and closes those the agent opened that are gone:
//!
//! - **The firewall the H04 baseline uses**: `ufw` when the host has it, else `firewalld` while it
//!   runs. A host with neither has nothing to open, and nothing is installed.
//! - **Only what the agent opened is closed.** A port the host already let in (the operator's own
//!   rule) is left as it is, then and later. What the agent opened is kept in
//!   `<state>/edge-ports.json` and in the artefact ledger, so an uninstall closes it too.
//! - **Each wanted port is opened again at each sync**, which is idempotent, so a rule removed by
//!   hand comes back with the next state.
//! - The port is opened to every client: the edge itself closes it to those a route's `ip_allow`
//!   leaves out.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_edge_api::{EdgeState, L4Protocol};
use tokio::sync::Mutex;

use crate::artefacts::{Kind, Ledger};

/// A node port and its transport, written `15432/tcp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Port {
    /// The port.
    pub port: u16,
    /// Its transport.
    pub protocol: L4Protocol,
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.port, self.protocol.as_str())
    }
}

impl FromStr for Port {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (port, protocol) = text
            .split_once('/')
            .ok_or_else(|| format!("`{text}` is not `<port>/<tcp|udp>`"))?;
        let protocol = match protocol {
            "tcp" => L4Protocol::Tcp,
            "udp" => L4Protocol::Udp,
            _ => return Err(format!("`{text}`: the transport is `tcp` or `udp`")),
        };
        let port = port
            .parse()
            .map_err(|_| format!("`{text}`: the port is a number"))?;
        Ok(Self { port, protocol })
    }
}

/// The node ports `state`'s layer-4 routes listen on.
#[must_use]
pub fn node_ports(state: &EdgeState) -> BTreeSet<Port> {
    state
        .l4_routes
        .iter()
        .map(|r| Port {
            port: r.node_port,
            protocol: r.protocol,
        })
        .collect()
}

/// What opening a port did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// The firewall lets it in now, by a rule this call added.
    Added,
    /// The firewall let it in already.
    AlreadyOpen,
    /// The host has no firewall this agent drives: nothing to open.
    NoFirewall,
}

/// A host firewall.
#[async_trait]
pub trait Firewall: Send + Sync {
    /// Lets `port` in.
    ///
    /// # Errors
    /// Why the firewall refused.
    async fn open(&self, port: Port) -> Result<Opened, String>;

    /// Removes the rule that lets `port` in; nothing when there is none.
    ///
    /// # Errors
    /// Why the firewall refused.
    async fn close(&self, port: Port) -> Result<(), String>;
}

/// What a command printed (its standard output and error) and whether it succeeded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ran {
    /// It exited 0.
    pub success: bool,
    /// Standard output, then standard error.
    pub out: String,
}

/// Runs a host command.
#[async_trait]
pub trait Exec: Send + Sync {
    /// Runs `argv`: `None` when its program is not on the host.
    async fn run(&self, argv: &[&str]) -> Option<Ran>;
}

/// The host's own commands.
pub struct SystemExec;

#[async_trait]
impl Exec for SystemExec {
    async fn run(&self, argv: &[&str]) -> Option<Ran> {
        let (program, rest) = argv.split_first()?;
        let output = tokio::process::Command::new(program)
            .args(rest)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(std::time::Duration::from_secs(60), output)
            .await
            .ok()?
            .ok()?;
        let mut out = String::from_utf8_lossy(&output.stdout).into_owned();
        out.push_str(&String::from_utf8_lossy(&output.stderr));
        Some(Ran {
            success: output.status.success(),
            out,
        })
    }
}

/// Which firewall the host has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Ufw,
    Firewalld,
    None,
}

/// The host's firewall, through `ufw` or `firewall-cmd`.
pub struct HostFirewall {
    exec: Arc<dyn Exec>,
}

impl HostFirewall {
    /// The firewall `exec` drives.
    #[must_use]
    pub fn new(exec: Arc<dyn Exec>) -> Self {
        Self { exec }
    }

    /// `ufw` when the host has it, else `firewalld` while it runs (the H04 baseline's order).
    async fn tool(&self) -> Tool {
        if self.exec.run(&["ufw", "version"]).await.is_some() {
            return Tool::Ufw;
        }
        match self.exec.run(&["firewall-cmd", "--state"]).await {
            Some(ran) if ran.success => Tool::Firewalld,
            _ => Tool::None,
        }
    }

    async fn must(&self, argv: &[&str]) -> Result<Ran, String> {
        let ran = self
            .exec
            .run(argv)
            .await
            .ok_or_else(|| format!("`{}` did not run", argv.join(" ")))?;
        if ran.success {
            Ok(ran)
        } else {
            Err(format!("`{}`: {}", argv.join(" "), ran.out.trim()))
        }
    }
}

#[async_trait]
impl Firewall for HostFirewall {
    async fn open(&self, port: Port) -> Result<Opened, String> {
        let rule = port.to_string();
        match self.tool().await {
            Tool::Ufw => {
                // `ufw` says "Skipping adding existing rule" for a rule it has.
                let ran = self.must(&["ufw", "allow", &rule]).await?;
                Ok(if ran.out.contains("Skipping") {
                    Opened::AlreadyOpen
                } else {
                    Opened::Added
                })
            }
            Tool::Firewalld => {
                let query = format!("--query-port={rule}");
                if self
                    .exec
                    .run(&["firewall-cmd", &query])
                    .await
                    .is_some_and(|ran| ran.success)
                {
                    return Ok(Opened::AlreadyOpen);
                }
                // Kept across reloads, and in force now without one.
                let add = format!("--add-port={rule}");
                self.must(&["firewall-cmd", "--permanent", &add]).await?;
                self.must(&["firewall-cmd", &add]).await?;
                Ok(Opened::Added)
            }
            Tool::None => Ok(Opened::NoFirewall),
        }
    }

    async fn close(&self, port: Port) -> Result<(), String> {
        let rule = port.to_string();
        match self.tool().await {
            Tool::Ufw => {
                let ran = self
                    .exec
                    .run(&["ufw", "delete", "allow", &rule])
                    .await
                    .ok_or("`ufw` did not run")?;
                // A rule already gone is closed.
                if ran.success || ran.out.contains("non-existent") {
                    Ok(())
                } else {
                    Err(format!("`ufw delete allow {rule}`: {}", ran.out.trim()))
                }
            }
            Tool::Firewalld => {
                let remove = format!("--remove-port={rule}");
                self.must(&["firewall-cmd", "--permanent", &remove]).await?;
                self.must(&["firewall-cmd", &remove]).await.map(|_| ())
            }
            Tool::None => Ok(()),
        }
    }
}

/// Why a port is in the ledger, for the uninstall plan.
const PURPOSE: &str = "a node port the edge opened in the host firewall";

/// The node ports the agent opened, and the firewall it opens them in.
pub struct Ports {
    firewall: Arc<dyn Firewall>,
    /// `edge-ports.json`, when the node keeps state.
    path: Option<PathBuf>,
    ledger: Option<Arc<Ledger>>,
    opened: Mutex<BTreeSet<Port>>,
}

impl Ports {
    /// The ports `firewall` lets in for the edge, kept under `state_dir` and in `ledger`.
    #[must_use]
    pub fn new(
        firewall: Arc<dyn Firewall>,
        state_dir: Option<&Path>,
        ledger: Option<Arc<Ledger>>,
    ) -> Self {
        let path = state_dir.map(|d| d.join("edge-ports.json"));
        let opened = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
            .unwrap_or_default()
            .iter()
            .filter_map(|p| p.parse().ok())
            .collect();
        Self {
            firewall,
            path,
            ledger,
            opened: Mutex::new(opened),
        }
    }

    /// The ports the agent opened.
    pub async fn opened(&self) -> BTreeSet<Port> {
        self.opened.lock().await.clone()
    }

    /// Opens each of `wanted`, and closes each port the agent opened that is not.
    ///
    /// # Errors
    /// What the firewall refused, every port's; the others are done all the same.
    pub async fn sync(&self, wanted: &BTreeSet<Port>) -> Result<(), String> {
        let mut opened = self.opened.lock().await;
        if wanted.is_empty() && opened.is_empty() {
            return Ok(());
        }
        let mut refused = Vec::new();
        for port in wanted {
            match self.firewall.open(*port).await {
                Ok(Opened::Added) => {
                    if opened.insert(*port)
                        && let Some(ledger) = &self.ledger
                    {
                        ledger.record(Kind::Port, &port.to_string(), PURPOSE);
                    }
                }
                // The host's own rule, or the agent's from before: as it was.
                Ok(Opened::AlreadyOpen | Opened::NoFirewall) => {}
                Err(e) => refused.push(format!("opening {port}: {e}")),
            }
        }
        let gone: Vec<Port> = opened.difference(wanted).copied().collect();
        for port in gone {
            match self.firewall.close(port).await {
                Ok(()) => {
                    opened.remove(&port);
                    if let Some(ledger) = &self.ledger {
                        ledger.forget(Kind::Port, &port.to_string());
                    }
                }
                Err(e) => refused.push(format!("closing {port}: {e}")),
            }
        }
        self.keep(&opened);
        if refused.is_empty() {
            Ok(())
        } else {
            Err(refused.join("; "))
        }
    }

    fn keep(&self, opened: &BTreeSet<Port>) {
        let Some(path) = &self.path else {
            return;
        };
        let list: Vec<String> = opened.iter().map(ToString::to_string).collect();
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec(&list).unwrap_or_default())?;
            std::fs::rename(&tmp, path)
        };
        if let Err(e) = write() {
            tracing::warn!(error = %e, "edge: the opened ports could not be kept");
        }
    }
}

#[cfg(test)]
mod tests;
