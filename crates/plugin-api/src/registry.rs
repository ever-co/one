//! Registration — what a plugin contributes, and how it is taken back.
//!
//! Registration is **bookkeeping, never I/O**. A plugin declares its routes, pages, jobs and
//! subscriptions synchronously; anything fallible belongs in `init`, which runs first.
//!
//! Every contribution returns a [`Registration`] token that removes the contribution when
//! dropped. That is what makes "disable a plugin" a real operation rather than a restart: the
//! host drops the plugin's tokens in reverse order and the surface it added disappears.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::error::{PluginError, PluginResult};
use crate::manifest::{Capability, PluginId};

/// A thing a plugin contributed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Contribution {
    /// An HTTP route under the plugin's own prefix.
    Route {
        /// The path, relative to `/v1/{id}`.
        path: String,
    },
    /// A page in the app shell — a page is a plugin.
    Page {
        /// The app path, e.g. `/projects`.
        path: String,
    },
    /// A real-time topic namespace this plugin publishes, e.g. `hello:`.
    Topic {
        /// The topic prefix.
        prefix: String,
    },
    /// A subscription to committed facts by event-type prefix.
    Subscription {
        /// The event-type prefix, e.g. `time.` or `rank.claimed`.
        prefix: String,
    },
    /// A background job handler.
    Job {
        /// The job kind this plugin handles.
        kind: String,
    },
    /// A gate that may veto an action before it happens.
    Gate {
        /// The action this gate guards.
        action: String,
    },
    /// An admin surface.
    Admin {
        /// The admin section path.
        section: String,
    },
}

impl Contribution {
    /// The capability a plugin must declare before making this contribution.
    #[must_use]
    pub const fn required_capability(&self) -> Capability {
        match self {
            Self::Route { .. } => Capability::PluginRoute,
            Self::Page { .. } => Capability::Page,
            Self::Topic { .. } => Capability::RealtimeTopic,
            Self::Subscription { .. } => Capability::DbReadCore,
            Self::Job { .. } => Capability::JobsEnqueue,
            Self::Gate { .. } => Capability::Gate,
            Self::Admin { .. } => Capability::AdminUi,
        }
    }
}

/// An entry in the shared registry.
#[derive(Debug, Clone)]
pub struct Entry {
    /// Which plugin contributed it.
    pub plugin: PluginId,
    /// What was contributed.
    pub contribution: Contribution,
    /// The token id that owns it.
    pub token: u64,
}

/// The shared table of everything all plugins have contributed.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    entries: Arc<Mutex<Vec<Entry>>>,
    next_token: Arc<AtomicU64>,
}

impl Registry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything currently registered.
    ///
    /// Recovers from lock poisoning rather than panicking. The registry holds a plain list of
    /// contributions with no cross-entry invariant, so a panic elsewhere while the lock was held
    /// cannot leave it inconsistent — and taking the whole process down over a bookkeeping list
    /// would turn one plugin's bug into an outage.
    #[must_use]
    pub fn entries(&self) -> Vec<Entry> {
        self.locked().clone()
    }

    /// How many contributions are live.
    #[must_use]
    pub fn len(&self) -> usize {
        self.locked().len()
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether nothing is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn insert(&self, plugin: PluginId, contribution: Contribution) -> Registration {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        self.locked().push(Entry {
            plugin,
            contribution,
            token,
        });
        Registration {
            registry: self.clone(),
            token,
            revoked: AtomicBool::new(false),
        }
    }

    fn remove(&self, token: u64) {
        self.locked().retain(|e| e.token != token);
    }
}

/// A live contribution. Dropping it removes the contribution.
///
/// Holding the token is what keeps the surface alive, so a plugin that forgets its tokens
/// un-registers itself — which is the intended failure direction. Losing a surface is visible in
/// a test; a surface that outlives its plugin is a security bug.
#[derive(Debug)]
#[must_use = "dropping a Registration immediately un-registers the contribution"]
pub struct Registration {
    registry: Registry,
    token: u64,
    revoked: AtomicBool,
}

impl Registration {
    /// Removes the contribution now, rather than at drop.
    ///
    /// Idempotent: calling it twice, or calling it and then dropping, removes exactly once.
    pub fn revoke(&self) {
        if !self.revoked.swap(true, Ordering::SeqCst) {
            self.registry.remove(self.token);
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.revoke();
    }
}

/// The lifecycle state of a plugin, as the host sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginState {
    /// Constructed, nothing done yet.
    Installed,
    /// `init` completed.
    Initialised,
    /// `register` completed; contributions are live.
    Active,
    /// Stopped: contributions revoked, no further registration accepted.
    Stopped,
    /// A lifecycle call failed. The plugin contributes nothing.
    Errored,
}

/// The handle a plugin registers through.
///
/// Scoped to one plugin and one lifecycle: the host creates it, passes it to `register`, and
/// drops it. Every call is checked against the plugin's declared capabilities and its state, so a
/// plugin cannot contribute something it never declared, and cannot contribute after being
/// stopped.
pub struct Registrar<'a> {
    plugin: PluginId,
    capabilities: &'static [Capability],
    registry: &'a Registry,
    state: PluginState,
}

impl<'a> Registrar<'a> {
    /// Creates a registrar for one plugin.
    #[must_use]
    pub fn new(
        plugin: PluginId,
        capabilities: &'static [Capability],
        registry: &'a Registry,
        state: PluginState,
    ) -> Self {
        Self {
            plugin,
            capabilities,
            registry,
            state,
        }
    }

    /// Registers a contribution.
    ///
    /// # Errors
    /// - [`PluginError::Forbidden`] if the plugin did not declare the required capability.
    /// - [`PluginError::WrongState`] if the plugin is stopped or errored.
    pub fn add(&mut self, contribution: Contribution) -> PluginResult<Registration> {
        match self.state {
            PluginState::Stopped | PluginState::Errored => {
                return Err(PluginError::WrongState {
                    plugin: self.plugin.to_string(),
                    detail: format!("cannot register while {:?}", self.state),
                });
            }
            _ => {}
        }

        let needed = contribution.required_capability();
        if !self.capabilities.contains(&needed) {
            return Err(PluginError::Forbidden {
                plugin: self.plugin.to_string(),
                capability: needed,
            });
        }

        Ok(self.registry.insert(self.plugin, contribution))
    }

    /// Convenience: register a page.
    ///
    /// # Errors
    /// As [`Registrar::add`].
    pub fn page(&mut self, path: impl Into<String>) -> PluginResult<Registration> {
        self.add(Contribution::Page { path: path.into() })
    }

    /// Convenience: declare a real-time topic namespace.
    ///
    /// # Errors
    /// As [`Registrar::add`].
    pub fn topic(&mut self, prefix: impl Into<String>) -> PluginResult<Registration> {
        self.add(Contribution::Topic {
            prefix: prefix.into(),
        })
    }

    /// Convenience: subscribe to committed facts by event-type prefix.
    ///
    /// # Errors
    /// As [`Registrar::add`].
    pub fn subscribe(&mut self, prefix: impl Into<String>) -> PluginResult<Registration> {
        self.add(Contribution::Subscription {
            prefix: prefix.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Capability, Contribution, PluginId, PluginState, Registrar, Registry};
    use crate::error::PluginError;

    const ID: PluginId = PluginId::new("hello");
    static CAPS: &[Capability] = &[Capability::Page, Capability::DbReadCore];

    fn registrar(registry: &Registry, state: PluginState) -> Registrar<'_> {
        Registrar::new(ID, CAPS, registry, state)
    }

    #[test]
    fn a_contribution_is_live_until_its_token_drops() {
        let registry = Registry::new();
        {
            let mut r = registrar(&registry, PluginState::Initialised);
            let _page = r.page("/hello").expect("declared Page");
            assert_eq!(registry.len(), 1);
        } // token dropped here
        assert!(
            registry.is_empty(),
            "dropping the token must remove the contribution"
        );
    }

    #[test]
    fn revoking_twice_removes_exactly_once() {
        let registry = Registry::new();
        let mut r = registrar(&registry, PluginState::Initialised);
        let first = r.page("/a").expect("ok");
        let _second = r.page("/b").expect("ok");
        assert_eq!(registry.len(), 2);

        first.revoke();
        assert_eq!(registry.len(), 1);
        first.revoke(); // idempotent
        drop(first); // and the drop must not remove someone else's entry
        assert_eq!(
            registry.len(),
            1,
            "double revoke must not remove another contribution"
        );
    }

    #[test]
    fn registering_without_the_capability_is_forbidden() {
        let registry = Registry::new();
        let mut r = registrar(&registry, PluginState::Initialised);
        // CAPS grants Page and DbReadCore, but not Gate.
        let error = r
            .add(Contribution::Gate {
                action: "projects.create".into(),
            })
            .expect_err("gate was never declared");
        assert!(
            matches!(
                error,
                PluginError::Forbidden {
                    capability: Capability::Gate,
                    ..
                }
            ),
            "got {error:?}"
        );
        assert!(
            registry.is_empty(),
            "a denied registration must contribute nothing"
        );
    }

    #[test]
    fn a_stopped_plugin_cannot_register() {
        let registry = Registry::new();
        let mut r = registrar(&registry, PluginState::Stopped);
        let error = r.page("/hello").expect_err("stopped");
        assert!(
            matches!(error, PluginError::WrongState { .. }),
            "got {error:?}"
        );
        assert!(registry.is_empty());
    }

    #[test]
    fn contributions_map_to_the_capability_they_need() {
        assert_eq!(
            Contribution::Page { path: "/x".into() }.required_capability(),
            Capability::Page
        );
        assert_eq!(
            Contribution::Topic {
                prefix: "hello:".into()
            }
            .required_capability(),
            Capability::RealtimeTopic
        );
        assert_eq!(
            Contribution::Gate { action: "a".into() }.required_capability(),
            Capability::Gate
        );
    }
}
