//! Trigger kinds: what can start a run, and the [`FlowTriggers`] slot.
//!
//! A trigger kind is a registration over an **event** topic (`push` over `source.changed`,
//! `discovery.item.found`), a **schedule**, a **manual** run or a signed **webhook**. The `flows`
//! plugin consumes the outbox as one durable consumer that wants every event type an event kind
//! names ([`FlowTriggers::event_types`]); for each event it asks the kinds that match its type
//! which workflows' filters it fires ([`TriggerMatch::matches`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use ever_one_core::{Event, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::step::{Output, Registered};

/// Whether `id` is a valid trigger kind id: lower-case words of letters, digits and `_` joined by
/// dots (`push`, `discovery.item.found`), at most 64 characters.
#[must_use]
pub fn valid_trigger_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.split('.').all(|word| {
            let mut bytes = word.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_lowercase())
                && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Where a trigger kind's occurrences come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSource {
    /// Committed events of these types.
    Event {
        /// The event types (`source.changed`).
        types: &'static [&'static str],
    },
    /// A schedule the `flows` plugin keeps.
    Schedule,
    /// A person or an agent runs it.
    Manual,
    /// A signed request to the workflow's own address.
    Webhook,
}

impl TriggerSource {
    /// `event`, `schedule`, `manual` or `webhook`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Event { .. } => "event",
            Self::Schedule => "schedule",
            Self::Manual => "manual",
            Self::Webhook => "webhook",
        }
    }
}

fn any_object() -> Value {
    serde_json::json!({ "type": "object" })
}

/// One trigger kind.
#[derive(Debug, Clone, Copy)]
pub struct TriggerKindSpec {
    /// The id documents write (`push`, `discovery.item.found`).
    pub id: &'static str,
    /// The plugin that registers it.
    pub owner: &'static str,
    /// What a person calls it ("A push").
    pub title: &'static str,
    /// The list editor's line ("When {filter.branch} of {filter.resource} gets a push").
    pub sentence: &'static str,
    /// The JSON Schema of `filter`.
    pub filter: fn() -> Value,
    /// What a run started by it knows (`{{trigger.<field>}}`).
    pub fields: &'static [Output],
    /// Where its occurrences come from.
    pub source: TriggerSource,
    /// The debounce a trigger gets when it names none.
    pub debounce: Duration,
    /// Its subjects can be held (a maintenance window): events are released or dropped then.
    pub holdable: bool,
    /// A stand-in: a registration without this flag replaces it.
    pub fallback: bool,
}

impl TriggerKindSpec {
    /// A spec with the defaults: manual, any object as `filter`, no fields, no debounce, not
    /// holdable, not a fallback.
    #[must_use]
    pub const fn new(id: &'static str, owner: &'static str, title: &'static str) -> Self {
        Self {
            id,
            owner,
            title,
            sentence: title,
            filter: any_object,
            fields: &[],
            source: TriggerSource::Manual,
            debounce: Duration::ZERO,
            holdable: false,
            fallback: false,
        }
    }

    /// The declared field `name`.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<Output> {
        self.fields.iter().find(|f| f.name == name).copied()
    }

    /// What `flows.kinds` lists about it.
    #[must_use]
    pub fn describe(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "owner": self.owner,
            "title": self.title,
            "sentence": self.sentence,
            "filter": (self.filter)(),
            "fields": self.fields,
            "source": self.source.as_str(),
            "event_types": match self.source { TriggerSource::Event { types } => types, _ => &[] },
            "debounce_s": self.debounce.as_secs(),
            "holdable": self.holdable,
            "fallback": self.fallback,
        })
    }
}

/// What a subject is (a held subject holds the events about it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKind {
    /// A resource.
    Resource,
    /// A node.
    Node,
    /// An environment.
    Environment,
    /// A project.
    Project,
}

/// What an event is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Subject {
    /// Its kind.
    pub kind: SubjectKind,
    /// Its id.
    pub id: String,
}

/// An event that fires a trigger.
#[derive(Debug, Clone, PartialEq)]
pub struct Fired {
    /// What the run knows about it (names and ids, never content): `{{trigger.<field>}}`.
    pub fields: Map<String, Value>,
    /// What it is about, for holds.
    pub subject: Option<Subject>,
    /// Events with the same bucket within the debounce window start one run (a commit's id).
    pub bucket: String,
}

/// The workspace of an event whose topic is `<name>:<workspace>[:…]`.
#[must_use]
pub fn topic_workspace(event: &Event) -> Option<WorkspaceId> {
    event.topic.split(':').nth(1)?.parse().ok()
}

/// How an event kind decides which workflows an event fires.
pub trait TriggerMatch: Send + Sync {
    /// The event's workspace (default: the topic's `<name>:<workspace>`); `None` ignores it.
    fn workspace(&self, event: &Event) -> Option<WorkspaceId> {
        topic_workspace(event)
    }

    /// Whether `event` fires a trigger with `filter` (its placeholders already resolved), and
    /// what the run gets.
    fn matches(&self, filter: &Value, event: &Event) -> Option<Fired>;
}

/// A registered trigger kind.
#[derive(Clone)]
pub struct TriggerKind {
    /// What it is.
    pub spec: TriggerKindSpec,
    /// How events are matched (event kinds); `None` for the engine's own sources.
    pub matcher: Option<Arc<dyn TriggerMatch>>,
}

impl fmt::Debug for TriggerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TriggerKind")
            .field("spec", &self.spec)
            .field("matcher", &self.matcher.is_some())
            .finish()
    }
}

/// The slot trigger kinds are registered into. Cloning shares the same registry.
#[derive(Clone, Default)]
pub struct FlowTriggers {
    inner: Arc<RwLock<BTreeMap<&'static str, TriggerKind>>>,
}

impl fmt::Debug for FlowTriggers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl FlowTriggers {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a kind. An id is taken once, except that a registration that is not a fallback
    /// replaces a fallback one. An event kind needs a matcher.
    #[must_use = "a refused registration means the kind is not there"]
    pub fn register(
        &self,
        spec: TriggerKindSpec,
        matcher: Option<Arc<dyn TriggerMatch>>,
    ) -> Registered {
        if !valid_trigger_id(spec.id) {
            return Registered::Refused(format!("`{}` is not a trigger kind id", spec.id));
        }
        if spec.owner.is_empty() || spec.title.is_empty() {
            return Registered::Refused(format!("{} needs an owner and a title", spec.id));
        }
        if let TriggerSource::Event { types } = spec.source
            && (types.is_empty() || matcher.is_none())
        {
            return Registered::Refused(format!(
                "{} listens to events: it needs event types and a matcher",
                spec.id
            ));
        }
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        match map.get(spec.id) {
            None => {
                map.insert(spec.id, TriggerKind { spec, matcher });
                Registered::Added
            }
            Some(existing) if existing.spec.fallback && !spec.fallback => {
                map.insert(spec.id, TriggerKind { spec, matcher });
                Registered::Replaced
            }
            Some(existing) => Registered::Refused(format!(
                "trigger kind `{}` is already registered by {}",
                existing.spec.id, existing.spec.owner
            )),
        }
    }

    /// The kind `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<TriggerKind> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Every registered kind, by id.
    #[must_use]
    pub fn all(&self) -> Vec<TriggerKind> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// The registered ids, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Every event type an event kind listens to (the trigger consumer's `wants`).
    #[must_use]
    pub fn event_types(&self) -> BTreeSet<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(|kind| match kind.spec.source {
                TriggerSource::Event { types } => Some(types.iter().copied()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// The event kinds that listen to `event_type`.
    #[must_use]
    pub fn listening(&self, event_type: &str) -> Vec<TriggerKind> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|kind| {
                matches!(kind.spec.source, TriggerSource::Event { types } if types.contains(&event_type))
            })
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{FlowTriggers, TriggerKindSpec, TriggerSource, topic_workspace, valid_trigger_id};
    use crate::step::Registered;
    use crate::testing::ScriptedTrigger;
    use ever_one_core::{Event, WorkspaceId};
    use serde_json::json;
    use std::sync::Arc;

    fn event(topic: &str, kind: &str) -> Event {
        Event::new(
            ulid::Ulid::new(),
            1,
            topic,
            kind,
            time::OffsetDateTime::UNIX_EPOCH,
            json!({ "resource": "res_1" }),
        )
    }

    #[test]
    fn trigger_ids_keep_their_dots() {
        assert!(valid_trigger_id("discovery.item.found"));
        assert!(valid_trigger_id("push"));
        for bad in ["", "Push", "a..b", ".a", "a.", "a-b"] {
            assert!(!valid_trigger_id(bad), "{bad}");
        }
    }

    #[test]
    fn event_kinds_need_a_matcher_and_ids_are_taken_once() {
        let triggers = FlowTriggers::new();
        let push = TriggerKindSpec {
            source: TriggerSource::Event {
                types: &["source.changed"],
            },
            ..TriggerKindSpec::new("push", "sources", "A push")
        };
        assert!(matches!(
            triggers.register(push, None),
            Registered::Refused(_)
        ));
        let matcher = Arc::new(ScriptedTrigger::new());
        assert_eq!(
            triggers.register(push, Some(matcher.clone())),
            Registered::Added
        );
        assert!(matches!(
            triggers.register(push, Some(matcher.clone())),
            Registered::Refused(_)
        ));
        // Control: a fallback is replaced by the owner's registration.
        let fake = TriggerKindSpec {
            fallback: true,
            source: TriggerSource::Event {
                types: &["fake.event"],
            },
            ..TriggerKindSpec::new("fake.event", "flow-steps-fake", "A fake event")
        };
        assert_eq!(
            triggers.register(fake, Some(matcher.clone())),
            Registered::Added
        );
        let real = TriggerKindSpec {
            fallback: false,
            owner: "real",
            ..fake
        };
        assert_eq!(triggers.register(real, Some(matcher)), Registered::Replaced);
        assert_eq!(
            triggers.event_types().into_iter().collect::<Vec<_>>(),
            vec!["fake.event", "source.changed"]
        );
        assert_eq!(triggers.listening("source.changed").len(), 1);
        assert!(triggers.listening("other").is_empty());
        // The engine's own sources need no matcher.
        assert_eq!(
            triggers.register(TriggerKindSpec::new("manual", "flows", "By hand"), None),
            Registered::Added
        );
    }

    #[test]
    fn the_workspace_comes_from_the_topic() {
        let ws = WorkspaceId::new();
        assert_eq!(
            topic_workspace(&event(&format!("discovery:{ws}"), "x")),
            Some(ws)
        );
        assert_eq!(
            topic_workspace(&event(&format!("sources:{ws}:extra"), "x")),
            Some(ws)
        );
        assert_eq!(topic_workspace(&event("staff", "x")), None);
        assert_eq!(topic_workspace(&event("a:not-an-id", "x")), None);
    }
}
