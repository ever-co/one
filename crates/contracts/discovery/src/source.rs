//! The platform's side of a scan: places that can be scanned, and the [`Sources`] slot.
//!
//! A [`DiscoverySource`] answers three questions for one kind of place: which places of this kind
//! does a workspace have ([`DiscoverySource::list`]), what runs at one of them
//! ([`DiscoverySource::scan`]), and, for an adopted item, please do this to it in place
//! ([`DiscoverySource::act`], after the place was handed the objects it may act on,
//! [`DiscoverySource::sync_aliases`]). A source may also say which platform events announce one of
//! its places coming online ([`DiscoverySource::online_events`]), so the place is scanned at once,
//! and say that what runs at one of its places changed, into the [`Changes`] slot (spec 080), so it
//! is scanned again. The `discovery` plugin owns everything else (storage, comparison of scans,
//! adoption records, surfaces) and knows no source by name.
//!
//! Providers are plugins: one for servers that run the node agent, one for attached Kubernetes
//! clusters, one per kind of connected account, and a fixture provider for tests and demos.
//! Each registers itself into [`Sources`], which the composition root provides.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adopt::{Action, AliasMap, Verb};
use crate::inventory::Inventory;
use crate::probe::ScanRequest;

/// One place that can be scanned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    /// The source kind's id (the provider's [`DiscoverySource::kind`]).
    pub kind: String,
    /// The place's id at its provider (a server's id, a cluster's id, an account's id).
    pub id: String,
    /// The name a person recognises.
    pub name: String,
    /// It can be scanned now (its agent is connected, its credentials work).
    #[serde(default)]
    pub online: bool,
    /// A short line about it (an address, a region, a version).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// Why a source did not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    /// The workspace has no such place.
    #[error("no such source")]
    NotFound,
    /// The place cannot be reached now; try again later.
    #[error("the source is offline: {0}")]
    Offline(String),
    /// The place cannot do this (an agent too old to scan, a verb the kind does not have here).
    #[error("not supported here: {0}")]
    Unsupported(String),
    /// The place refused.
    #[error("refused: {0}")]
    Refused(String),
    /// The place answered something that is not an inventory.
    #[error("the source's answer was not valid: {0}")]
    Invalid(String),
    /// The provider could not do its own work.
    #[error("the source failed: {0}")]
    Internal(String),
    /// A verb that changes what runs was sent and no answer came in time: it may have run.
    /// Asking again blindly may run it twice; look at the object's status first.
    #[error("not confirmed: {0}")]
    Unconfirmed(String),
}

impl SourceError {
    /// Whether asking again later may succeed without anything else changing.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(self, Self::Offline(_))
    }
}

/// One kind of place that can be scanned.
#[async_trait]
pub trait DiscoverySource: Send + Sync {
    /// The source kind's id: a kind id's shape (`node`, `kubernetes`, `account.<provider>`).
    fn kind(&self) -> &'static str;

    /// What a person calls it ("Servers").
    fn title(&self) -> &'static str;

    /// The places of this kind `workspace` has.
    ///
    /// # Errors
    /// [`SourceError::Internal`] when the provider cannot read its own state.
    async fn list(&self, workspace: WorkspaceId) -> Result<Vec<SourceRef>, SourceError>;

    /// Scans the place `id` of `workspace`. **Read-only by contract**: a scan creates, changes
    /// and restarts nothing at the place. The provider checks that the place belongs to the
    /// workspace; the answer is validated by the caller.
    ///
    /// # Errors
    /// [`SourceError`] says why there is no inventory.
    async fn scan(
        &self,
        workspace: WorkspaceId,
        id: &str,
        request: &ScanRequest,
    ) -> Result<Inventory, SourceError>;

    /// The verbs this source can carry out in place on an item of `kind`.
    fn verbs(&self, kind: &str) -> Vec<Verb> {
        let _ = kind;
        Vec::new()
    }

    /// Why this source carries out fewer verbs on an item of `kind` than the kind lists, in one
    /// sentence a person reads as it is ("control of cluster workloads comes with the Kubernetes
    /// target"). `None` when there is nothing to say; a plan shows it next to the missing verbs.
    fn verbs_note(&self, kind: &str) -> Option<&'static str> {
        let _ = kind;
        None
    }

    /// Whether each place says which of [`DiscoverySource::verbs`] it carries out now (a server's
    /// agent does, as its owner allows). The platform then offers, shows and asks for only what the
    /// place last said ([`crate::Inventory::in_place`] on a scan, [`Synced::offer`] in its answer
    /// to an alias map), and nothing before it said anything. `false` (the default): the source's
    /// verbs are its places' verbs.
    fn verbs_from_place(&self) -> bool {
        false
    }

    /// Why the place does not carry out `verb` on an item of `kind` now, given what it last said
    /// it allows (`allows`: `off`, `read`, `control`, or empty when it did not say), in one
    /// sentence a person reads as it is. Shown on the plan and the adoption next to the verbs the
    /// place does not offer, and answered when one of them is asked for (nothing is sent then).
    fn not_offered(&self, kind: &str, verb: Verb, allows: &str) -> String {
        let _ = allows;
        format!(
            "this place does not carry out `{}` on a {kind} now",
            verb.as_str()
        )
    }

    /// [`DiscoverySource::not_offered`], given all the place last said (`offer`), so a source can
    /// also say why a place whose owner allows a verb does not offer it (its
    /// [`crate::InPlaceOffer::unlogged`]). The platform asks this one; by default it is
    /// [`DiscoverySource::not_offered`] with what the place allows.
    fn not_offered_by(&self, kind: &str, verb: Verb, offer: &crate::adopt::InPlaceOffer) -> String {
        self.not_offered(kind, verb, &offer.allows)
    }

    /// Asks the place `id` of `workspace` to carry out `action` on an adopted item. The caller
    /// has checked that the item is adopted and that the person may do this, and has sent the
    /// place's alias map first ([`DiscoverySource::sync_aliases`]).
    ///
    /// # Errors
    /// [`SourceError::Unsupported`] unless the provider implements the verb.
    async fn act(
        &self,
        workspace: WorkspaceId,
        id: &str,
        action: &Action,
    ) -> Result<Value, SourceError> {
        let _ = (workspace, id);
        Err(SourceError::Unsupported(format!(
            "{} cannot {} in place",
            self.kind(),
            action.verb.as_str()
        )))
    }

    /// Hands the place `id` of `workspace` the whole set of objects it may act on: every item
    /// adopted there, as the platform names it ([`AliasMap`]; spec 080 decision 23). `plan` is
    /// the id of the plan the person confirmed. A place acts only on objects of the last map it
    /// was given, so the caller sends it before an act and after each adoption or release. The
    /// default keeps nothing, for a source that needs no map.
    ///
    /// The place takes the entries it may act on and drops the others, naming each with why
    /// ([`Synced::refused`]): one entry it will not take never stops the rest. It may say what it
    /// carries out now ([`Synced::offer`]).
    ///
    /// # Errors
    /// [`SourceError`] says why the place did not take the map: [`SourceError::Offline`] (try
    /// again later); [`SourceError::Refused`] (it will not take this map at all, saying why; the
    /// map it had stays: a place older than the per-entry answer); [`SourceError::Unsupported`]
    /// (it cannot take a map now, so it acts on no adopted object and offers nothing).
    /// `principal` is who caused the new map (the person who adopted, released or acts), for the
    /// place's own audit line.
    async fn sync_aliases(
        &self,
        workspace: WorkspaceId,
        id: &str,
        aliases: &AliasMap,
        plan: &str,
        principal: Option<&str>,
    ) -> Result<Synced, SourceError> {
        let _ = (workspace, id, aliases, plan, principal);
        Ok(Synced::default())
    }

    /// The event types (of the platform's outbox) that announce one of this source's places
    /// coming online, so the platform can scan it at once (spec 080 decision 13: a server is
    /// scanned when its agent first links). None by default.
    fn online_events(&self) -> &'static [&'static str] {
        &[]
    }

    /// The place an event of [`DiscoverySource::online_events`] announces, read from the
    /// event's type and payload; `None` when the event does not name a place of a workspace.
    fn came_online(&self, event_type: &str, payload: &Value) -> Option<PlaceOnline> {
        let _ = (event_type, payload);
        None
    }

    /// The shortest time between two scheduled scans of one of its places (spec 081 decision 5:
    /// an account at a provider with rate limits is scanned hourly). The platform scans a place at
    /// the longer of this and the workspace's own period. `None` (the default): the workspace's
    /// period alone.
    fn scan_period(&self) -> Option<Duration> {
        None
    }
}

/// The most characters of a place's reason for one entry it would not take that the platform
/// keeps.
pub const MAX_REFUSED_WHY: usize = 500;

/// One entry of an alias map that the place would not take, and why, in its words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedAlias {
    /// The entry's resource (the name the platform gave it).
    pub resource: String,
    /// Why the place will not act on it.
    pub why: String,
}

/// A place's answer to an alias map ([`DiscoverySource::sync_aliases`]): the map is in force
/// without the entries it names here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Synced {
    /// The entries the place would not take, each with why; the rest of the map is in force.
    pub refused: Vec<RefusedAlias>,
    /// What the place carries out now, when it says ([`crate::InPlaceOffer`]).
    pub offer: Option<crate::adopt::InPlaceOffer>,
}

impl Synced {
    /// The answer as it came from outside, bounded: at most one refusal per entry of a full map,
    /// each resource cleaned and cut to [`crate::adopt::MAX_ALIAS_FIELD`] bytes (one left empty is
    /// left out), each reason cut to [`MAX_REFUSED_WHY`] characters, and the offer
    /// [`crate::InPlaceOffer::bounded`].
    #[must_use]
    pub fn bounded(self) -> Self {
        Self {
            refused: self
                .refused
                .into_iter()
                .filter_map(|refused| {
                    let mut resource = crate::inventory::clean_text(&refused.resource);
                    resource.truncate(resource.floor_char_boundary(crate::adopt::MAX_ALIAS_FIELD));
                    (!resource.is_empty()).then(|| RefusedAlias {
                        resource,
                        why: crate::inventory::clean_text(&refused.why)
                            .chars()
                            .take(MAX_REFUSED_WHY)
                            .collect(),
                    })
                })
                .take(crate::adopt::MAX_ALIASES)
                .collect(),
            offer: self.offer.map(crate::adopt::InPlaceOffer::bounded),
        }
    }

    /// Why the place would not take the entry of `resource`, when it would not.
    #[must_use]
    pub fn refused(&self, resource: &str) -> Option<&str> {
        self.refused
            .iter()
            .find(|refused| refused.resource == resource)
            .map(|refused| refused.why.as_str())
    }
}

/// A place that came online, as a source reads it from an event
/// ([`DiscoverySource::came_online`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceOnline {
    /// The workspace the place belongs to.
    pub workspace: WorkspaceId,
    /// The place's id at its source.
    pub id: String,
    /// What names this coming online (an agent process's boot id): the platform acts once per
    /// session, however often the event is delivered.
    pub session: String,
}

/// The slot discovery sources are registered into. Cloning shares the same registry.
#[derive(Clone, Default)]
pub struct Sources {
    inner: Arc<RwLock<BTreeMap<&'static str, Arc<dyn DiscoverySource>>>>,
}

impl std::fmt::Debug for Sources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.kinds()).finish()
    }
}

impl Sources {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `source`. A kind that is already registered keeps its first provider, and a
    /// malformed kind id is ignored; both answer `false`.
    pub fn register(&self, source: Arc<dyn DiscoverySource>) -> bool {
        let kind = source.kind();
        if !crate::kinds::valid_kind(kind) {
            return false;
        }
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(kind) {
            return false;
        }
        map.insert(kind, source);
        true
    }

    /// The provider of `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn DiscoverySource>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(kind)
            .cloned()
    }

    /// Every provider, sorted by kind.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<dyn DiscoverySource>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// The registered kinds, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

/// A place whose source said that what runs there changed (spec 080: a server's agent saw its
/// container engine change).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlaceChanged {
    /// The workspace the place belongs to.
    pub workspace: WorkspaceId,
    /// The source's kind ([`DiscoverySource::kind`]).
    pub kind: &'static str,
    /// The place's id at its source.
    pub id: String,
}

/// What the platform does when a place changed: the `discovery` plugin scans it again.
pub trait ChangeListener: Send + Sync {
    /// Takes the change and returns at once: it is called where the change arrives (a server
    /// agent's link, on its reading path), so it never waits.
    fn changed(&self, place: PlaceChanged);
}

/// The slot a source says changes into and the platform listens on (one listener). Cloning
/// shares it. A change said while nobody listens is dropped: the place keeps its scheduled scans.
#[derive(Clone, Default)]
pub struct Changes {
    listener: ever_one_core::BoundSlot<dyn ChangeListener>,
}

ever_one_core::single_provider_slot!(Changes, listener, dyn ChangeListener);

impl std::fmt::Debug for Changes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Changes")
            .field("listening", &self.listening())
            .finish()
    }
}

impl Changes {
    /// A slot nobody listens on yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes `listener` the one that hears every change. A slot that has one keeps it and
    /// answers `false`.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn listen(
        &self,
        listener: Arc<dyn ChangeListener>,
    ) -> Result<bool, ever_one_core::OneError> {
        self.listener.install_first(listener)
    }

    /// Whether anyone listens: a source checks it before it does any work to say a change (the
    /// platform listens only when it scans on change).
    #[must_use]
    pub fn listening(&self) -> bool {
        self.listener.is_installed()
    }

    /// Says that `place` changed: `false` when nobody listens.
    pub fn changed(&self, place: PlaceChanged) -> bool {
        let listener = self
            .listener
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        listener.is_some_and(|listener| {
            listener.changed(place);
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;

    use super::{DiscoverySource, SourceError, SourceRef, Sources};
    use crate::adopt::{Action, AliasMap, Verb};
    use crate::inventory::{Inventory, Item};
    use crate::probe::ScanRequest;

    struct Fixture(&'static str);

    #[async_trait]
    impl DiscoverySource for Fixture {
        fn kind(&self) -> &'static str {
            self.0
        }
        fn title(&self) -> &'static str {
            "Fixtures"
        }
        async fn list(&self, _workspace: WorkspaceId) -> Result<Vec<SourceRef>, SourceError> {
            Ok(vec![SourceRef {
                kind: self.0.into(),
                id: "one".into(),
                name: "One".into(),
                online: true,
                detail: String::new(),
            }])
        }
        async fn scan(
            &self,
            _workspace: WorkspaceId,
            id: &str,
            _request: &ScanRequest,
        ) -> Result<Inventory, SourceError> {
            if id != "one" {
                return Err(SourceError::NotFound);
            }
            Ok(Inventory::assemble(
                0,
                0,
                vec![],
                vec![Item::new("unit", "a", "a")],
            ))
        }
    }

    #[tokio::test]
    async fn a_source_registers_once_per_kind_and_acting_is_unsupported_by_default() {
        let sources = Sources::new();
        assert!(sources.register(Arc::new(Fixture("fixture"))));
        assert!(
            !sources.register(Arc::new(Fixture("fixture"))),
            "the first provider stays"
        );
        assert!(!sources.register(Arc::new(Fixture("Not A Kind"))));
        assert_eq!(sources.kinds(), vec!["fixture"]);

        let source = sources.clone().get("fixture").unwrap();
        let workspace = WorkspaceId::new();
        assert_eq!(source.list(workspace).await.unwrap().len(), 1);
        let inventory = source
            .scan(workspace, "one", &ScanRequest::default())
            .await
            .unwrap();
        assert_eq!(inventory.items.len(), 1);
        assert_eq!(
            source.scan(workspace, "two", &ScanRequest::default()).await,
            Err(SourceError::NotFound)
        );
        assert_eq!(source.verbs("unit"), [] as [crate::adopt::Verb; 0]);
        assert_eq!(source.verbs_note("unit"), None, "nothing to say by default");
        let action = Action::new("unit:a", Verb::Restart, serde_json::Value::Null);
        assert!(matches!(
            source.act(workspace, "one", &action).await,
            Err(SourceError::Unsupported(_))
        ));
        // A source that needs no alias map takes any, and announces no place coming online.
        assert_eq!(
            source
                .sync_aliases(workspace, "one", &AliasMap::default(), "adp_1", None)
                .await,
            Ok(super::Synced::default())
        );
        // Its verbs are its own, not its places'; a verb it does not carry out is said plainly.
        assert!(!source.verbs_from_place());
        assert!(
            source
                .not_offered("unit", Verb::Stop, "")
                .contains("`stop` on a unit")
        );
        assert_eq!(source.online_events(), [] as [&str; 0]);
        assert_eq!(
            source.scan_period(),
            None,
            "the workspace's period by default"
        );
        assert!(
            source
                .came_online("compute.node_linked", &serde_json::json!({}))
                .is_none()
        );
        assert!(SourceError::Offline(String::new()).retryable());
        assert!(!SourceError::NotFound.retryable());
    }

    /// Spec 080: a source says a place changed into the slot; the one listener hears it, and a
    /// change said before anyone listens is dropped.
    #[test]
    fn a_change_reaches_the_one_listener_and_none_is_heard_without_it() {
        use std::sync::Mutex;

        use super::{ChangeListener, Changes, PlaceChanged};

        #[derive(Default)]
        struct Heard(Mutex<Vec<PlaceChanged>>);
        impl ChangeListener for Heard {
            fn changed(&self, place: PlaceChanged) {
                self.0.lock().unwrap().push(place);
            }
        }

        let changes = Changes::new();
        let place = PlaceChanged {
            workspace: WorkspaceId::new(),
            kind: "node",
            id: "tgt_1".into(),
        };
        assert!(!changes.changed(place.clone()), "nobody listens yet");
        assert!(!changes.listening());
        let first = Arc::new(Heard::default());
        assert!(changes.clone().listen(first.clone()).unwrap());
        assert!(changes.listening(), "a clone shares the slot");
        let second = Arc::new(Heard::default());
        assert!(
            !changes.listen(second.clone()).unwrap(),
            "the first listener stays"
        );
        assert!(changes.changed(place.clone()));
        assert_eq!(*first.0.lock().unwrap(), vec![place]);
        assert!(second.0.lock().unwrap().is_empty());
        assert!(format!("{changes:?}").contains("listening: true"));
    }

    #[test]
    fn a_places_answer_to_a_map_is_bounded_and_names_each_refused_entry() {
        use super::{MAX_REFUSED_WHY, RefusedAlias, Synced};

        let answer = Synced {
            refused: vec![
                RefusedAlias {
                    resource: "res_ssh".into(),
                    why: format!("never operated\u{7}{}", "x".repeat(900)),
                },
                RefusedAlias {
                    resource: "res_gone".into(),
                    why: "this node did not find it".into(),
                },
            ],
            offer: None,
        }
        .bounded();
        let why = answer.refused("res_ssh").unwrap();
        assert!(why.starts_with("never operated") && !why.contains('\u{7}'));
        assert_eq!(why.chars().count(), MAX_REFUSED_WHY);
        assert_eq!(
            answer.refused("res_gone"),
            Some("this node did not find it")
        );
        assert_eq!(
            answer.refused("res_web"),
            None,
            "the rest of the map is in force"
        );
    }

    #[test]
    fn an_action_carries_the_resource_principal_and_plan_only_when_set() {
        let bare = Action::new("unit:a.service", Verb::Status, serde_json::Value::Null);
        assert_eq!(
            serde_json::to_value(&bare).unwrap(),
            serde_json::json!({ "item": "unit:a.service", "verb": "status" })
        );
        let full = bare
            .with_resource("adp_1")
            .with_principal("acc_1")
            .with_plan("adp_1");
        let wire = serde_json::to_value(&full).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({ "item": "unit:a.service", "verb": "status",
                                "resource": "adp_1", "principal": "acc_1", "plan": "adp_1" })
        );
        // An older sender's action (no resource, principal or plan) still reads.
        let old: Action =
            serde_json::from_value(serde_json::json!({ "item": "unit:a.service", "verb": "logs" }))
                .unwrap();
        assert!(old.resource.is_empty() && old.principal.is_none() && old.plan.is_none());
        assert_eq!(serde_json::from_value::<Action>(wire).unwrap(), full);
    }
}
