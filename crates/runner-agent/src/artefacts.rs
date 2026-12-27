//! Everything the agent and its installer create on a host (spec 025 / H04): one ledger, written at
//! creation through one helper, so that uninstalling removes exactly what was created and says so
//! first.
//!
//! - The agent's own entries live in `<state>/artefacts.json` ([`Ledger::record`]).
//! - The installer (the SSH bootstrap's frozen scripts, or the paste command) lists what it
//!   created in `/etc/ever-one/artefacts`, one `<kind> <name>` per line.
//!
//! Workloads are not artefacts: they belong to the person and are found by their
//! `ever.managed=true` label when an uninstall is asked to delete them.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

/// The installer's list, relative to the host's root.
pub const MANIFEST: &str = "etc/ever-one/artefacts";

/// What kind of thing an artefact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A file (a host path).
    File,
    /// A directory and what is in it (a host path).
    Dir,
    /// A systemd unit (its name).
    Unit,
    /// An engine container (its name).
    Container,
    /// An engine volume (its name).
    Volume,
    /// An engine network (its name).
    Network,
    /// A node port let in by the host firewall (`15432/tcp`; spec 027 / H06).
    Port,
    /// A host account (spec 088 decision 8: the app gateway's user).
    User,
    /// A host group (spec 088 decision 8: the edge's group).
    Group,
}

impl Kind {
    fn parse(text: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(text.to_owned())).ok()
    }
}

/// One thing created on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artefact {
    /// Its kind.
    pub kind: Kind,
    /// A host path, a unit's or an engine object's name.
    pub name: String,
    /// Why it exists, for the uninstall plan.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub purpose: String,
}

/// The ledger.
#[derive(Debug, Default)]
pub struct Ledger {
    path: Option<PathBuf>,
    root: PathBuf,
    lock: Mutex<()>,
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

impl Ledger {
    /// The ledger under `state_dir`, reading the installer's list under the host's `root`.
    #[must_use]
    pub fn at(state_dir: Option<&Path>, root: &Path) -> Self {
        Self {
            path: state_dir.map(|d| d.join("artefacts.json")),
            root: root.to_path_buf(),
            lock: Mutex::new(()),
        }
    }

    fn own(&self) -> Vec<Artefact> {
        self.path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Records an artefact the agent created, once. A failure to write is logged.
    pub fn record(&self, kind: Kind, name: &str, purpose: &str) {
        let Some(path) = &self.path else {
            return;
        };
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut own = self.own();
        if own.iter().any(|a| a.kind == kind && a.name == name) {
            return;
        }
        own.push(Artefact {
            kind,
            name: name.to_owned(),
            purpose: purpose.to_owned(),
        });
        let written = serde_json::to_vec_pretty(&own)
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_private(path, &bytes));
        if let Err(e) = written {
            tracing::warn!(error = %e, "artefacts: an entry could not be written");
        }
    }

    /// Forgets an artefact the agent recorded and has removed itself since (a node port it
    /// closed). A failure to write is logged.
    pub fn forget(&self, kind: Kind, name: &str) {
        let Some(path) = &self.path else {
            return;
        };
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut own = self.own();
        let before = own.len();
        own.retain(|a| !(a.kind == kind && a.name == name));
        if own.len() == before {
            return;
        }
        let written = serde_json::to_vec_pretty(&own)
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_private(path, &bytes));
        if let Err(e) = written {
            tracing::warn!(error = %e, "artefacts: an entry could not be removed");
        }
    }

    /// The installer's entries.
    fn installed(&self) -> Vec<Artefact> {
        let Ok(text) = std::fs::read_to_string(self.root.join(MANIFEST)) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| {
                let (kind, name) = line.trim().split_once(char::is_whitespace)?;
                Some(Artefact {
                    kind: Kind::parse(kind)?,
                    name: name.trim().to_owned(),
                    purpose: "installed with the agent".into(),
                })
            })
            .filter(|a| !a.name.is_empty())
            .collect()
    }

    /// Everything recorded: the installer's entries, then the agent's, each once.
    #[must_use]
    pub fn all(&self) -> Vec<Artefact> {
        let mut out = self.installed();
        for a in self.own() {
            if !out.iter().any(|b| b.kind == a.kind && b.name == a.name) {
                out.push(a);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Ledger, MANIFEST};

    #[test]
    fn the_ledger_joins_the_installers_list_and_the_agents_own_entries_once() {
        let root = std::env::temp_dir().join(format!("ever-one-artefacts-{}", ulid::Ulid::new()));
        let state = root.join("var/lib/ever-one");
        std::fs::create_dir_all(root.join("etc/ever-one")).unwrap();
        std::fs::write(
            root.join(MANIFEST),
            "unit ever-one-agent.service\nfile /usr/local/bin/ever-node\nbogus line\n\ndir /etc/ever-one\n",
        )
        .unwrap();
        let ledger = Ledger::at(Some(&state), &root);
        ledger.record(Kind::Dir, "/var/lib/ever-one", "the agent's state");
        ledger.record(Kind::Dir, "/var/lib/ever-one", "the agent's state");
        ledger.record(Kind::Dir, "/etc/ever-one", "settings");
        let all = ledger.all();
        let names: Vec<(Kind, &str)> = all.iter().map(|a| (a.kind, a.name.as_str())).collect();
        assert_eq!(
            names,
            [
                (Kind::Unit, "ever-one-agent.service"),
                (Kind::File, "/usr/local/bin/ever-node"),
                (Kind::Dir, "/etc/ever-one"),
                (Kind::Dir, "/var/lib/ever-one"),
            ]
        );
        // Without a state directory nothing is kept, and nothing fails.
        Ledger::at(None, &root).record(Kind::File, "/x", "");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
