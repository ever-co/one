//! `ever-one-adopted` — acting on adopted things where they run (spec 080 / H59 decision 23).
//!
//! A person adopts a container, a Compose stack or a service the scan found; nothing at the
//! place changes. After that the platform may ask the node agent for the thing's status or log,
//! or to start, stop, restart or reload it, **in place**. The agent's `adopted.*` commands check
//! the alias map and call the providers of this crate through the contract's
//! [`InPlace`](ever_one_discovery_api::InPlace) seam:
//!
//! - [`EngineThings`] (kinds `container` and `stack`): the container engine's API over its Unix
//!   socket, with a client of its own ([`http`]);
//! - [`HostUnits`] (kind `unit`): the host's service manager, through its control program and
//!   the journal's reader, run with a fixed argument vector by a [`Runner`];
//! - [`files`]: the agent's own state files of this feature, readable by their owner only;
//! - [`own`]: where the agent itself runs (the host, or a container it never acts on).
//!
//! Nothing here creates or deletes anything, runs a command string it was given, or reaches an
//! object by a name that did not pass its kind's grammar. [`standard`] is what a binary composes.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ever_one_discovery_api::InPlaceSet;

pub mod engine;
pub mod files;
pub mod http;
pub mod own;
pub mod units;

pub use engine::EngineThings;
pub use http::{Engine, EngineError, Reply, SocketEngine};
pub use units::{HostUnits, Ran, RunError, Runner, SystemRunner};

/// The providers of a node agent whose host root is `host_root` (`/` when it runs on the host)
/// and whose container engine, if any, answers at `engine_socket`: containers and stacks through
/// the engine when there is a socket, services through the service manager always (controlled
/// only on the host itself).
#[must_use]
pub fn standard(host_root: &Path, engine_socket: Option<&Path>) -> InPlaceSet {
    let mut set = InPlaceSet::new();
    if let Some(socket) = engine_socket {
        set = set.with(Arc::new(EngineThings::at(socket)));
    }
    set.with(Arc::new(HostUnits::new(host_root, Arc::new(SystemRunner))))
}

/// Where an agent keeps this feature's files when its own state directory is not set and it
/// runs on the host as the superuser.
pub const DEFAULT_STATE_DIR: &str = "/var/lib/ever-one";

/// The directory this feature keeps its files in: `configured` (the agent's state directory)
/// when set; otherwise [`DEFAULT_STATE_DIR`], created owner-only, when the agent runs on the host
/// (`host_root` is `/`, it is not in a container) as the superuser; otherwise none. The caller
/// checks the directory before using it ([`files::check_dir`]).
///
/// # Errors
/// The default directory could not be created or is not safe to use: what is wrong with it.
pub fn state_dir(configured: Option<&Path>, host_root: &Path) -> Result<Option<PathBuf>, String> {
    let on_host_as_root = host_root == Path::new("/")
        && !own::in_a_container(Path::new("/"))
        && files::running_as_root();
    let Some(dir) = choose_state_dir(configured.map(Path::to_path_buf), on_host_as_root) else {
        return Ok(None);
    };
    if configured.is_none() {
        files::prepare_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    Ok(Some(dir))
}

/// [`state_dir`]'s choice, without touching the disk.
fn choose_state_dir(configured: Option<PathBuf>, on_host_as_root: bool) -> Option<PathBuf> {
    configured.or_else(|| on_host_as_root.then(|| PathBuf::from(DEFAULT_STATE_DIR)))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ever_one_discovery_api::Verb;

    use super::{DEFAULT_STATE_DIR, choose_state_dir, standard};

    #[test]
    fn the_state_directory_is_the_configured_one_or_the_default_on_the_host_as_root() {
        let set = Some(PathBuf::from("/srv/agent"));
        assert_eq!(choose_state_dir(set.clone(), true), set);
        assert_eq!(choose_state_dir(set.clone(), false), set);
        assert_eq!(
            choose_state_dir(None, true),
            Some(PathBuf::from(DEFAULT_STATE_DIR))
        );
        assert_eq!(
            choose_state_dir(None, false),
            None,
            "control: not root on the host"
        );
    }

    #[test]
    fn the_standard_set_acts_on_containers_stacks_and_services() {
        let set = standard(Path::new("/"), Some(Path::new("/var/run/docker.sock")));
        assert_eq!(set.kinds(), vec!["container", "stack", "unit"]);
        assert!(!set.verbs("container").contains(&Verb::Reload));
        // In a container, with the host's root mounted: services are read, not controlled.
        let mounted = standard(Path::new("/host"), None);
        assert_eq!(mounted.kinds(), vec!["unit"]);
        assert_eq!(mounted.verbs("unit"), vec![Verb::Status]);
    }
}
