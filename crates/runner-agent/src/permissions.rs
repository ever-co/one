//! The node's local permission layer (spec 025 / H04). Under the signature check (a command One
//! signed for this node), the agent itself decides what a command may touch on its host, so a
//! mistaken or a misused Ever One still cannot write where the host's owner did not allow it. Every
//! refusal says why, goes back to One and is written to the audit file.
//!
//! - **Read-only mode** (the agent policy's `read_only`): every command that changes the host is
//!   refused; reads pass, and so does `policy.apply` (how the mode is turned off).
//! - **Forbidden paths** ([`FORBIDDEN`]): a command naming a path under one of them (its payload's
//!   `path`, `paths`, `root`, `target`) is refused, to read or to write.
//! - **Permitted roots**: a command that writes or removes a path does so only under a permitted
//!   root: the agent's own directories, and the roots adoptions added ([`Permissions::adopt`]).
//!   They grow only with adoption, never by a command's say.
//! - **Created versus adopted**: a root that was adopted is the host owner's: One may change what
//!   is inside it, but a command never removes the root itself.
//!
//! A path is judged as written (no symbolic link is followed); one with a `..` part is refused.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use ever_one_node_proto::command::{self, Command};

use crate::policy::Policy;

/// Paths no command touches.
pub const FORBIDDEN: &[&str] = &[
    "/boot",
    "/dev",
    "/proc",
    "/sys",
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/etc/sudoers.d",
    "/etc/ssh",
    "/root/.ssh",
];

/// The agent's own directories: it writes there whatever the host is.
const OWN: &[&str] = &["/var/lib/ever-one", "/run/ever-one", "/etc/ever-one"];

/// The payload keys that name host paths.
const PATH_KEYS: &[&str] = &["path", "paths", "root", "target"];

/// What a command does to a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Reads it.
    Read,
    /// Writes in it.
    Write,
    /// Removes it.
    Remove,
}

/// The layer.
#[derive(Debug)]
pub struct Permissions {
    policy: Arc<Policy>,
    roots: RwLock<BTreeSet<PathBuf>>,
    adopted: RwLock<BTreeSet<PathBuf>>,
}

/// Whether `command` changes the host: a task by the catalogue (`apply`, `agent.update`, …), a
/// command carrying a plan (every verb that changes something does), or one named by a verb that
/// writes (`files.write`, `adopted.remove`, `exec.open`, …).
#[must_use]
pub fn writes(command: &Command) -> bool {
    if command.name == command::POLICY_APPLY {
        return false;
    }
    let verb = command.name.rsplit('.').next().unwrap_or_default();
    command::is_task(&command.name)
        || command.plan.is_some()
        || command.name == command::IMAGES_PREPULL
        || matches!(
            verb,
            "write"
                | "create"
                | "put"
                | "set"
                | "delete"
                | "remove"
                | "apply"
                | "start"
                | "stop"
                | "restart"
                | "rotate"
                | "update"
                | "uninstall"
                | "adopt"
                | "restore"
                | "open"
                | "rekey"
                | "reencrypt"
                | "snapshot"
                | "snapshot_delete"
                | "wipe"
        )
}

/// What `command` does to the paths it names.
fn access(command: &Command) -> Access {
    let verb = command.name.rsplit('.').next().unwrap_or_default();
    if matches!(verb, "delete" | "remove" | "uninstall" | "wipe") {
        Access::Remove
    } else if writes(command) {
        Access::Write
    } else {
        Access::Read
    }
}

/// The host paths `command`'s payload names.
fn paths(command: &Command) -> Vec<String> {
    let mut out = Vec::new();
    for key in PATH_KEYS {
        match command.payload.get(*key) {
            Some(serde_json::Value::String(p)) => out.push(p.clone()),
            Some(serde_json::Value::Array(items)) => {
                out.extend(items.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            }
            _ => {}
        }
    }
    out
}

/// `path` as written, without `.` parts; `None` when it is relative or has a `..` part.
fn plain(path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    if !path.starts_with('/') {
        return None;
    }
    let mut out = PathBuf::from("/");
    for part in p.components() {
        match part {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => out.push(name),
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn under(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

impl Permissions {
    /// The layer over `policy` (for read-only mode), with the agent's own directories and
    /// `state_dir` permitted.
    #[must_use]
    pub fn new(policy: Arc<Policy>, state_dir: Option<&Path>) -> Self {
        let mut roots: BTreeSet<PathBuf> = OWN.iter().map(PathBuf::from).collect();
        if let Some(dir) = state_dir.and_then(|d| plain(&d.to_string_lossy())) {
            roots.insert(dir);
        }
        Self {
            policy,
            roots: RwLock::new(roots),
            adopted: RwLock::new(BTreeSet::new()),
        }
    }

    /// Permits writing under `root`, which an adoption brought under the node (the only way the
    /// permitted roots grow). A forbidden or unreadable root is refused.
    ///
    /// # Errors
    /// Why `root` cannot be adopted.
    pub fn adopt(&self, root: &str) -> Result<(), String> {
        let path = plain(root).ok_or_else(|| format!("`{root}` is not an absolute plain path"))?;
        if path == Path::new("/") || FORBIDDEN.iter().any(|f| under(&path, Path::new(f))) {
            return Err(format!("`{root}` is forbidden: it cannot be adopted"));
        }
        self.adopted
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.clone());
        self.roots
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path);
        Ok(())
    }

    /// Whether `access` to `path` is allowed; why not otherwise.
    ///
    /// # Errors
    /// The reason, for One and the audit file.
    pub fn path(&self, path: &str, access: Access) -> Result<(), String> {
        let Some(p) = plain(path) else {
            return Err(format!(
                "`{path}` is not an absolute path without `..`: it cannot be judged"
            ));
        };
        if let Some(f) = FORBIDDEN.iter().find(|f| under(&p, Path::new(f))) {
            return Err(format!("`{path}` is under `{f}`, which no command touches"));
        }
        if access == Access::Read {
            return Ok(());
        }
        let roots = self.roots.read().unwrap_or_else(PoisonError::into_inner);
        if !roots.iter().any(|r| under(&p, r)) {
            return Err(format!(
                "`{path}` is outside the roots this node may write (its own directories and the \
                 adopted ones)"
            ));
        }
        if access == Access::Remove
            && self
                .adopted
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&p)
        {
            return Err(format!(
                "`{path}` was adopted, not created: One changes what is in it and never removes it"
            ));
        }
        Ok(())
    }

    /// Whether `command` may run here; why not otherwise.
    ///
    /// # Errors
    /// The reason, for One and the audit file.
    pub fn allows(&self, command: &Command) -> Result<(), String> {
        if writes(command) && self.policy.current().read_only {
            return Err(format!(
                "this node is read-only by its agent policy: `{}` changes the host",
                command.name
            ));
        }
        let access = access(command);
        for path in paths(command) {
            self.path(&path, access)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_node_proto::command::Command;
    use ever_one_node_proto::policy::{EffectivePolicy, PolicyApply};
    use serde_json::{Value, json};

    use super::{Access, Permissions};
    use crate::policy::Policy;

    fn command(name: &str, payload: Value) -> Command {
        Command {
            id: "cmd_1".into(),
            key: "k".into(),
            name: name.into(),
            payload,
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        }
    }

    /// A forbidden path is refused with the reason; a root added by an adoption becomes writable
    /// while its sibling stays refused; an adopted root is never removed.
    #[test]
    fn paths_follow_forbidden_permitted_and_adopted() {
        let layer = Permissions::new(Arc::new(Policy::default()), None);
        let shadow = layer
            .allows(&command("files.read", json!({ "path": "/etc/shadow" })))
            .unwrap_err();
        assert!(shadow.contains("/etc/shadow"), "{shadow}");
        assert!(
            layer
                .allows(&command(
                    "files.read",
                    json!({ "path": "/srv/app/config.yml" })
                ))
                .is_ok(),
            "reading outside the roots is allowed"
        );
        let write = |path: &str| command("files.write", json!({ "path": path }));
        assert!(layer.allows(&write("/srv/app/config.yml")).is_err());
        layer.adopt("/srv/app").unwrap();
        assert!(
            layer.allows(&write("/srv/app/config.yml")).is_ok(),
            "adopted"
        );
        assert!(
            layer.allows(&write("/srv/other/config.yml")).is_err(),
            "its sibling is not"
        );
        assert!(
            layer.allows(&write("/var/lib/ever-one/x")).is_ok(),
            "the agent's own"
        );
        assert!(layer.path("/srv/app/old.log", Access::Remove).is_ok());
        assert!(
            layer.path("/srv/app", Access::Remove).is_err(),
            "adopted, not created"
        );
        assert!(layer.allows(&write("/srv/app/../../etc/passwd")).is_err());
        assert!(layer.adopt("/etc/ssh").is_err());
        assert!(
            layer
                .allows(&command(
                    "files.write",
                    json!({ "paths": ["/srv/app/a", "/boot/x"] })
                ))
                .is_err(),
            "every named path is judged"
        );
    }

    /// In read-only mode every write is refused; reads and `policy.apply` pass.
    #[test]
    fn read_only_mode_refuses_every_write() {
        let dir = std::env::temp_dir().join(format!("one-perms-{}", ulid::Ulid::new()));
        let policy = Arc::new(Policy::at(Some(&dir)));
        let layer = Permissions::new(policy.clone(), Some(&dir));
        assert!(
            layer.allows(&command("apply", json!({}))).is_ok(),
            "the control"
        );
        let read_only = EffectivePolicy {
            read_only: true,
            ..EffectivePolicy::default()
        };
        policy
            .keep(PolicyApply {
                hash: read_only.hash(),
                policy: read_only,
            })
            .unwrap();
        for name in [
            "apply",
            "agent.update",
            "edge.apply",
            "images.prepull",
            "exec.open",
            "files.write",
            "volume.create",
            "volume.rekey",
            "volume.reencrypt",
            "volume.snapshot",
            "volume.snapshot_delete",
            "volume.restore",
            "volume.wipe",
        ] {
            let refused = layer.allows(&command(name, json!({}))).unwrap_err();
            assert!(refused.contains("read-only"), "{name}: {refused}");
        }
        for name in [
            "observe",
            "facts",
            "logs.range",
            "images.list",
            "policy.apply",
            "volume.inspect",
            "volume.list",
        ] {
            assert!(layer.allows(&command(name, json!({}))).is_ok(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
