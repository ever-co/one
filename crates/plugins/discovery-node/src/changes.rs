//! A server's agent says that what runs there changed (spec 080): its `inventory.changed`
//! event ([`CHANGED_EVENT`]) arrives on the agent's link, and the place it names is said into
//! the [`Changes`] slot, where the platform scans it again.
//!
//! The event names the server; the place is the server's node target, found through the target
//! directory ([`TargetDirectory::of_server`]). A server that is no workspace's node target (a
//! platform server) is no place. While one server's lookup is under way, more of its events are
//! the same change and are dropped: the agent says a burst of changes once, and the platform scans
//! a place at most once per window anyway. While nobody listens (the platform does not scan on
//! change), an event costs nothing: it is not looked up.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use ever_one_deploy_api::workload_target::{TargetDirectory, TargetKind};
use ever_one_discovery_api::{CHANGED_EVENT, Changes, PlaceChanged};
use ever_one_node_proto::NodeSink;
use ever_one_node_proto::frame::Event;

use crate::KIND;

/// The sink that takes `inventory.changed` off every agent's link.
#[derive(Clone)]
pub(crate) struct ChangeSink {
    directory: TargetDirectory,
    changes: Changes,
    /// The servers whose lookup is under way.
    resolving: Arc<Mutex<HashSet<String>>>,
}

impl ChangeSink {
    pub(crate) fn new(directory: TargetDirectory, changes: Changes) -> Self {
        Self {
            directory,
            changes,
            resolving: Arc::default(),
        }
    }

    fn resolving(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.resolving
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// How many servers are being looked up.
    #[cfg(test)]
    pub(crate) fn looking_up(&self) -> usize {
        self.resolving().len()
    }

    /// The place `server` is, said into the slot when it is one.
    async fn say(&self, server: &str) {
        let place = match self.directory.of_server(server).await {
            Ok(Some(target)) if target.kind == TargetKind::Node => {
                target.workspace.map(|workspace| PlaceChanged {
                    workspace,
                    kind: KIND,
                    id: target.id,
                })
            }
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(%server, error = %e,
                    "discovery-node: a change on a server was left: the target directory could not be read");
                None
            }
        };
        // Done before it is said: a change that arrives from now on is looked up again.
        self.resolving().remove(server);
        if let Some(place) = place {
            self.changes.changed(place);
        }
    }
}

impl NodeSink for ChangeSink {
    fn event(&self, server: &str, event: &Event) {
        if event.kind != CHANGED_EVENT || !self.changes.listening() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if !self.resolving().insert(server.to_owned()) {
            return;
        }
        let (sink, server) = (self.clone(), server.to_owned());
        runtime.spawn(async move { sink.say(&server).await });
    }
}
