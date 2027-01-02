//! Adoption in place: what a person agrees to, and what an adopted item can then be asked to do.
//!
//! Adopting is a record on the platform's side. The promise is in [`Effect`]: the default, and
//! the only effect a scan-and-adopt flow may have, is [`Effect::None`]: nothing at the place the
//! item runs is created, changed, restarted or relabelled. Anything stronger is a different
//! action with its own confirmation.
//!
//! # Operating an adopted thing where it runs (spec 080 decisions 23 to 26)
//!
//! After adoption the platform may ask a node to show an object's status or log, or to start,
//! stop, restart or reload it, **where it is**. The node acts only on objects the platform named
//! in an [`AliasMap`]: the platform's resource id, the item kind, and the object's own name at
//! that place. Everything else is refused before anything runs.
//!
//! - the node commands are [`ALIASES_COMMAND`] (replace the whole map, payload an [`AliasMap`])
//!   and `adopted.<verb>` for each verb of [`IN_PLACE`] ([`Verb::command`], payload an
//!   [`ActRequest`]);
//! - an [`InPlace`] provider knows how to act on the objects of some kinds (containers and
//!   stacks through the engine, services through the service manager); an [`InPlaceSet`] is what
//!   a binary composes;
//! - the answers have one shape per verb: [`StatusAnswer`] for `status`, [`LogsAnswer`] for
//!   `logs`, [`ActAnswer`] for the verbs that change something;
//! - a place says which verbs it carries out now ([`InPlaceOffer`]: what its owner allows, of what
//!   its providers can do), on every scan and in its answer to an alias map; the platform offers
//!   nothing else and asks for nothing else. A map's entries the place will not take are dropped
//!   and named in its answer; the rest of the map is in force.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::inventory::{Item, State, key_of};
use crate::kinds::valid_kind;
use crate::redact;

/// What an adopted item can be asked to do where it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    /// Say how it is now.
    Status,
    /// Read its log.
    Logs,
    /// Start it.
    Start,
    /// Stop it.
    Stop,
    /// Restart it.
    Restart,
    /// Make it re-read its configuration without a restart.
    Reload,
    /// Run a command inside it.
    Exec,
    /// Take a backup of its data.
    Backup,
}

impl Verb {
    /// Every verb.
    pub const ALL: &'static [Self] = &[
        Self::Status,
        Self::Logs,
        Self::Start,
        Self::Stop,
        Self::Restart,
        Self::Reload,
        Self::Exec,
        Self::Backup,
    ];

    /// The name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Logs => "logs",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Reload => "reload",
            Self::Exec => "exec",
            Self::Backup => "backup",
        }
    }

    /// The verb named `text`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|verb| verb.as_str() == text)
    }

    /// The verb only reads: it cannot change what runs.
    #[must_use]
    pub const fn read_only(self) -> bool {
        matches!(self, Self::Status | Self::Logs)
    }

    /// The node command that carries the verb out in place: `adopted.<verb>`.
    #[must_use]
    pub fn command(self) -> String {
        format!("{COMMAND_PREFIX}{}", self.as_str())
    }

    /// The verb a node command `adopted.<verb>` carries out; `None` for any other name
    /// ([`ALIASES_COMMAND`] included).
    #[must_use]
    pub fn from_command(name: &str) -> Option<Self> {
        name.strip_prefix(COMMAND_PREFIX).and_then(Self::parse)
    }
}

/// The prefix of every node command of this module (reserved for spec 080 / H59 in the node
/// protocol's catalogue).
pub const COMMAND_PREFIX: &str = "adopted.";

/// The node command that replaces the node's whole [`AliasMap`]. Its payload is the map
/// (`{ "aliases": [ … ] }`); it needs the id of the plan the person confirmed.
pub const ALIASES_COMMAND: &str = "adopted.aliases";

/// The verbs a node agent carries out in place, each as the command `adopted.<verb>`.
pub const IN_PLACE: &[Verb] = &[
    Verb::Status,
    Verb::Logs,
    Verb::Start,
    Verb::Stop,
    Verb::Restart,
    Verb::Reload,
];

/// What an operation changes at the place the item runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Nothing: no object is created, changed, restarted or relabelled.
    #[default]
    None,
    /// Metadata only (a label, an annotation); what runs is byte-equal before and after.
    Metadata,
    /// What runs is restarted or replaced.
    Restart,
}

/// What adopting one item means, shown to the person before they confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptionPlan {
    /// The item's key.
    pub item: String,
    /// The item's kind.
    pub kind: String,
    /// The name the resource gets.
    pub name: String,
    /// What changes where the item runs.
    #[serde(default)]
    pub effect: Effect,
    /// What the adopted item can be asked to do at this source.
    #[serde(default)]
    pub verbs: Vec<Verb>,
    /// Items adopted along with it (a stack's containers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub includes: Vec<String>,
    /// What the person should know first (a database without a backup, a port open to the
    /// internet).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One request to an adopted item.
///
/// Build one with [`Action::new`] and the `with_*` methods: later specs add fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    /// The item's key at its source.
    pub item: String,
    /// What to do.
    pub verb: Verb,
    /// The verb's own arguments (`{"lines": 200}` for logs). Never a secret value.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub args: Value,
    /// The platform's name for the adopted object: the [`Alias::resource`] the source last sent in
    /// its alias map ([`crate::DiscoverySource::sync_aliases`]). It is the adopted item's resource
    /// id once adopted items are resources (spec 080), and the adoption's id (`adp_…`) until then.
    /// Empty when the caller has none (a source without an alias map ignores it).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resource: String,
    /// Who asked (an account id), for the place's own audit line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The id of the plan the person confirmed, which a verb that changes what runs needs at the
    /// place (spec 080 decision 23). Until plans are signed into the node's session (spec 025 H04),
    /// the adoption's id stands for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The act's idempotency key: the same key is the same act, which a place carries out once
    /// and answers again from its record (a retry after a lost answer re-attaches instead of
    /// running the verb twice). `None`: a new act every time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl Action {
    /// `verb` with `args` on the item `item`, with no resource, principal, plan or key yet.
    #[must_use]
    pub fn new(item: impl Into<String>, verb: Verb, args: Value) -> Self {
        Self {
            item: item.into(),
            verb,
            args,
            resource: String::new(),
            principal: None,
            plan: None,
            key: None,
        }
    }

    /// The same action under the idempotency key `key`.
    #[must_use]
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// The same action on the adopted object the platform calls `resource`.
    #[must_use]
    pub fn with_resource(mut self, resource: impl Into<String>) -> Self {
        self.resource = resource.into();
        self
    }

    /// The same action on behalf of `principal`.
    #[must_use]
    pub fn with_principal(mut self, principal: impl Into<String>) -> Self {
        self.principal = Some(principal.into());
        self
    }

    /// The same action under the confirmed plan `plan`.
    #[must_use]
    pub fn with_plan(mut self, plan: impl Into<String>) -> Self {
        self.plan = Some(plan.into());
        self
    }
}

// ── The alias map ────────────────────────────────────────────────────────────────────────────

/// The most entries an [`AliasMap`] holds.
pub const MAX_ALIASES: usize = 2_000;

/// The longest field of an [`Alias`], in bytes.
pub const MAX_ALIAS_FIELD: usize = 255;

/// One adopted object at one place: the platform's name for it and the place's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alias {
    /// The platform's resource id of the adopted item.
    pub resource: String,
    /// The item's kind ([`crate::kinds::CONTAINER`], [`crate::kinds::STACK`],
    /// [`crate::kinds::UNIT`], …).
    pub kind: String,
    /// The object's own name at this place: a container's name, a Compose project's name, a
    /// service's unit name (`shop.service`).
    pub native: String,
}

/// Every object a node may act on, as the platform last sent it. An object that is not in the
/// map is refused, whatever the command says.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AliasMap {
    /// The entries, at most [`MAX_ALIASES`], one per resource.
    #[serde(default)]
    pub aliases: Vec<Alias>,
}

/// Why an [`AliasMap`] was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AliasError {
    /// More than [`MAX_ALIASES`] entries.
    #[error("an alias map holds at most {MAX_ALIASES} entries; this one has {0}")]
    TooMany(usize),
    /// A field of one entry is malformed.
    #[error("alias {index}: `{field}` {why}")]
    Field {
        /// The entry's position in the list.
        index: usize,
        /// The field's name.
        field: &'static str,
        /// What is wrong with it.
        why: &'static str,
    },
    /// Two entries name one resource.
    #[error("alias {index}: the resource is already in the map")]
    Duplicate {
        /// The second entry's position in the list.
        index: usize,
    },
}

impl Alias {
    /// The inventory key of the object this alias names (`<kind>:<native>`), when the native
    /// name is a key as it is: printable ASCII without spaces and short enough not to be
    /// shortened. `None` otherwise: such a name cannot be matched to exactly one found item.
    #[must_use]
    pub fn key(&self) -> Option<String> {
        let exact = format!("{}:{}", self.kind, self.native);
        (key_of(&self.kind, &self.native) == exact).then_some(exact)
    }
}

impl AliasMap {
    /// The map of `aliases`, checked with [`AliasMap::validate`].
    ///
    /// # Errors
    /// [`AliasError`] says what is wrong with the list.
    pub fn new(aliases: Vec<Alias>) -> Result<Self, AliasError> {
        let map = Self { aliases };
        map.validate()?;
        Ok(map)
    }

    /// Checks the map: at most [`MAX_ALIASES`] entries; every field present, at most
    /// [`MAX_ALIAS_FIELD`] bytes and without control characters; every kind a kind id; one
    /// entry per resource.
    ///
    /// # Errors
    /// [`AliasError`] names the first entry that is wrong.
    pub fn validate(&self) -> Result<(), AliasError> {
        if self.aliases.len() > MAX_ALIASES {
            return Err(AliasError::TooMany(self.aliases.len()));
        }
        let mut seen = std::collections::BTreeSet::new();
        for (index, alias) in self.aliases.iter().enumerate() {
            for (field, value) in [
                ("resource", &alias.resource),
                ("kind", &alias.kind),
                ("native", &alias.native),
            ] {
                let why = if value.is_empty() {
                    Some("is empty")
                } else if value.len() > MAX_ALIAS_FIELD {
                    Some("is longer than 255 bytes")
                } else if value.chars().any(char::is_control) {
                    Some("holds a control character")
                } else {
                    None
                };
                if let Some(why) = why {
                    return Err(AliasError::Field { index, field, why });
                }
            }
            if !valid_kind(&alias.kind) {
                return Err(AliasError::Field {
                    index,
                    field: "kind",
                    why: "is not a kind id",
                });
            }
            if !seen.insert(alias.resource.as_str()) {
                return Err(AliasError::Duplicate { index });
            }
        }
        Ok(())
    }

    /// The entry of `resource`, if the platform named it.
    #[must_use]
    pub fn lookup(&self, resource: &str) -> Option<&Alias> {
        self.aliases.iter().find(|alias| alias.resource == resource)
    }

    /// How many entries the map has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.aliases.len()
    }

    /// Whether the map is empty (a node that adopted nothing acts on nothing).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.aliases.is_empty()
    }
}

/// The payload of `adopted.<verb>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActRequest {
    /// The platform's resource id of the adopted item; the node looks it up in its
    /// [`AliasMap`].
    pub resource: String,
    /// The verb's own arguments (`{"lines": 200}` for `logs`). Never a secret value.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub args: Value,
}

// ── Providers ────────────────────────────────────────────────────────────────────────────────

/// Why an [`InPlace`] provider did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActError {
    /// The object is not at this place (any more).
    #[error("the object is not at this place")]
    NotFound,
    /// This place cannot do this to the object (no engine here, an agent in a container asked to
    /// control a service).
    #[error("not supported here: {0}")]
    Unsupported(String),
    /// The provider refuses (a name that is not a name of this kind of object).
    #[error("refused: {0}")]
    Refused(String),
    /// The verb's arguments are not what it takes.
    #[error("invalid arguments: {0}")]
    Invalid(String),
    /// It was tried and failed.
    #[error("failed: {message}")]
    Failed {
        /// What failed, for a person.
        message: String,
        /// The last lines of what the tool printed, redacted (empty when there was none).
        output_tail: Vec<String>,
    },
}

impl ActError {
    /// A failure without output.
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            output_tail: Vec::new(),
        }
    }
}

/// Acts on objects of some kinds where they run. A provider never creates or deletes anything,
/// never runs a command string it was given, and takes the object's name only from an [`Alias`].
#[async_trait]
pub trait InPlace: Send + Sync {
    /// The item kinds this provider acts on.
    fn kinds(&self) -> Vec<&'static str>;

    /// The verbs it can carry out on an object of `kind` at this place.
    fn verbs(&self, kind: &str) -> Vec<Verb>;

    /// The ids of the probes that find what this provider acts on (`engine`, `units`): a scan in
    /// which one of them did not finish may have missed such an object; one in which they all
    /// finished did not, whatever another probe did. Empty (the default): every probe counts.
    fn probes(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// Why `verb` is not among [`InPlace::verbs`] of `kind` here, for the person who asked.
    fn unsupported(&self, kind: &str, verb: Verb) -> String {
        format!("`{}` is not available for a {kind} here", verb.as_str())
    }

    /// Whether `alias` may be in a node's alias map at all, given `item`, the inventory item the
    /// node itself found under the alias's key. The caller has already checked that the item
    /// exists, that its kind is adoptable, and the predicate the platform's plan applies too
    /// ([`crate::admission::refusal`]: not managed by Ever One, not a part of the system, not a
    /// service the host cannot do without); a provider adds what only it knows (a name its tool
    /// would never give, the agent's own container). `Err` says why not, for a person.
    ///
    /// # Errors
    /// The reason the alias is refused.
    fn admit(&self, alias: &Alias, item: &Item) -> Result<(), String> {
        let _ = (alias, item);
        Ok(())
    }

    /// Carries `verb` out on the object `alias` names, with the verb's `args`. The answer has
    /// the verb's shape: [`StatusAnswer`], [`LogsAnswer`] or [`ActAnswer`].
    ///
    /// `deadline` is the moment the caller stops waiting (the command's expiry). A provider that
    /// acts in several steps checks the time left before each step and answers before it, saying
    /// which steps were not attempted, rather than being cut off half-way.
    ///
    /// # Errors
    /// [`ActError`] says why nothing (or not everything) was done.
    async fn act(
        &self,
        alias: &Alias,
        verb: Verb,
        args: &Value,
        deadline: Option<Instant>,
    ) -> Result<Value, ActError>;
}

/// The providers a binary was built with, by item kind. The first provider registered for a
/// kind keeps it. Cloning copies the list (the providers are shared).
#[derive(Clone, Default)]
pub struct InPlaceSet {
    by_kind: BTreeMap<&'static str, Arc<dyn InPlace>>,
}

impl std::fmt::Debug for InPlaceSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.kinds()).finish()
    }
}

impl InPlaceSet {
    /// An empty set: it acts on nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The set with `provider` added for each of its kinds that no provider has yet (a malformed
    /// kind id is ignored).
    #[must_use]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "the builder shape of `ProbeSet::with`: the caller hands the provider over"
    )]
    pub fn with(mut self, provider: Arc<dyn InPlace>) -> Self {
        for kind in provider.kinds() {
            if valid_kind(kind) {
                self.by_kind
                    .entry(kind)
                    .or_insert_with(|| Arc::clone(&provider));
            }
        }
        self
    }

    /// The set with every kind of `other` added that it does not have yet.
    #[must_use]
    pub fn merge(mut self, other: Self) -> Self {
        for (kind, provider) in other.by_kind {
            self.by_kind.entry(kind).or_insert(provider);
        }
        self
    }

    /// The provider of `kind`.
    #[must_use]
    pub fn provider(&self, kind: &str) -> Option<Arc<dyn InPlace>> {
        self.by_kind.get(kind).cloned()
    }

    /// The ids of the probes that find things of `kind` ([`InPlace::probes`]); empty when no
    /// provider of `kind` says (then every probe counts).
    #[must_use]
    pub fn probes(&self, kind: &str) -> Vec<&'static str> {
        self.by_kind
            .get(kind)
            .map_or_default(|provider| provider.probes())
    }

    /// The kinds some provider acts on, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        self.by_kind.keys().copied().collect()
    }

    /// The verbs available for `kind` at this place (none without a provider).
    #[must_use]
    pub fn verbs(&self, kind: &str) -> Vec<Verb> {
        self.by_kind
            .get(kind)
            .map_or_default(|provider| provider.verbs(kind))
    }
}

// ── What a place offers ──────────────────────────────────────────────────────────────────────

/// The most kinds an [`InPlaceOffer`] names.
pub const MAX_OFFER_KINDS: usize = 64;

/// What a place carries out in place on an adopted thing now (spec 080): the verbs its owner allows
/// and its providers can do, by item kind. A node's agent puts it on every scan
/// ([`crate::Inventory::in_place`]) and on its answer to an alias map; the platform offers nothing
/// else and asks for nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InPlaceOffer {
    /// What the place's owner allows: `off`, `read` or `control` (a server agent's
    /// `ONE_AGENT_ADOPTED`); empty when the place does not say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub allows: String,
    /// The verbs carried out now, by kind; a kind with none is left out. A verb this side does not
    /// know is never offered.
    #[serde(default)]
    pub verbs: BTreeMap<String, Vec<String>>,
    /// The owner allows `control`, but the place keeps no log of its changes (a server agent with
    /// no usable state directory), so it offers none of them. Left out when false; an older place
    /// never says it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unlogged: bool,
    /// The owner allows `read` or `control`, but the place cannot tell that a request comes from
    /// this platform (a server agent that has not pinned this platform's command key: it has no
    /// certificate from it yet), so it takes no alias map and offers nothing (spec 025 decision
    /// 14). Left out when false; an older place never says it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsigned: bool,
}

impl InPlaceOffer {
    /// What the providers of `set` carry out in place, of the verbs the owner allows (`allowed`,
    /// said as `allows`).
    #[must_use]
    pub fn of(set: &InPlaceSet, allows: &str, allowed: &[Verb]) -> Self {
        let verbs = set
            .kinds()
            .into_iter()
            .filter_map(|kind| {
                let verbs: Vec<String> = set
                    .verbs(kind)
                    .into_iter()
                    .filter(|verb| IN_PLACE.contains(verb) && allowed.contains(verb))
                    .map(|verb| verb.as_str().to_owned())
                    .collect();
                (!verbs.is_empty()).then(|| (kind.to_owned(), verbs))
            })
            .collect();
        Self {
            allows: allows.to_owned(),
            verbs,
            unlogged: false,
            unsigned: false,
        }
    }

    /// The verbs offered for `kind` that this side knows, in [`IN_PLACE`]'s order.
    #[must_use]
    pub fn verbs(&self, kind: &str) -> Vec<Verb> {
        let named = self.verbs.get(kind);
        IN_PLACE
            .iter()
            .copied()
            .filter(|verb| named.is_some_and(|all| all.iter().any(|v| v == verb.as_str())))
            .collect()
    }

    /// Whether `verb` is offered for `kind`.
    #[must_use]
    pub fn offers(&self, kind: &str, verb: Verb) -> bool {
        self.verbs(kind).contains(&verb)
    }

    /// The offer as it came from outside, with what does not fit left out: `allows` unless it is
    /// `off`, `read` or `control`; a kind that is not a kind id, past the first
    /// [`MAX_OFFER_KINDS`]; a verb that is not one of [`IN_PLACE`]; `unlogged` unless `allows` is
    /// `control`; `unsigned` unless `allows` is `read` or `control`. Nothing is refused for it: a
    /// place that says too much offers less.
    #[must_use]
    pub fn bounded(self) -> Self {
        let unlogged = self.unlogged && self.allows == "control";
        let unsigned = self.unsigned && matches!(self.allows.as_str(), "read" | "control");
        let allows = if matches!(self.allows.as_str(), "off" | "read" | "control") {
            self.allows
        } else {
            String::new()
        };
        let verbs = self
            .verbs
            .into_iter()
            .filter(|(kind, _)| valid_kind(kind))
            .take(MAX_OFFER_KINDS)
            .filter_map(|(kind, verbs)| {
                let known: Vec<String> = IN_PLACE
                    .iter()
                    .filter(|verb| verbs.iter().any(|v| v == verb.as_str()))
                    .map(|verb| verb.as_str().to_owned())
                    .collect();
                (!known.is_empty()).then_some((kind, known))
            })
            .collect();
        Self {
            allows,
            verbs,
            unlogged,
            unsigned,
        }
    }
}

// ── Answers ──────────────────────────────────────────────────────────────────────────────────

/// One member of a group (a stack's containers): its name, its role in the group and its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberState {
    /// The member's own name at the place (a container's name).
    pub name: String,
    /// Its role in the group (a Compose service's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Its state.
    pub state: State,
    /// Why the verb failed on this member, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The answer of `status`: `{ "state": "running", "since": "…", "detail": "…" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusAnswer {
    /// `running`, `stopped`, `failed` or `unknown`.
    pub state: State,
    /// When it entered this state, as the place reports it (RFC 3339), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// One line more (an exit code, a health check's verdict, "2 of 3 running").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The members' states, for a group.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberState>,
}

impl StatusAnswer {
    /// An answer with `state` only.
    #[must_use]
    pub const fn of(state: State) -> Self {
        Self {
            state,
            since: None,
            detail: None,
            members: Vec::new(),
        }
    }
}

/// The answer of `start`, `stop`, `restart` and `reload`: the state read back after the act,
/// `{ "state": "running" }`, with the members' outcomes for a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActAnswer {
    /// The state after the act.
    pub state: State,
    /// What happened to each member, for a group.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberState>,
}

/// How many log lines `logs` returns without `{ "lines": n }`.
pub const DEFAULT_LOG_LINES: usize = 200;

/// The most log lines `logs` returns.
pub const MAX_LOG_LINES: usize = 2_000;

/// The longest log line `logs` returns, in characters; a longer line is cut.
pub const MAX_LOG_LINE: usize = 4_000;

/// The most bytes of log lines one answer carries (a node link frame is at most 1 MiB): the
/// oldest lines are left out first.
pub const MAX_LOG_BYTES: usize = 512 * 1024;

/// The answer of `logs`: `{ "lines": [ … ], "truncated": false }`, oldest line first.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LogsAnswer {
    /// The lines, oldest first, each at most [`MAX_LOG_LINE`] characters and passed through
    /// [`redact::url`].
    pub lines: Vec<String>,
    /// Lines were left out or cut to fit the bounds.
    #[serde(default)]
    pub truncated: bool,
}

impl LogsAnswer {
    /// The last `keep` of `lines` (at most [`MAX_LOG_LINES`]) as an answer: a trailing carriage
    /// return is dropped, user-info in URLs is removed, each line is cut to [`MAX_LOG_LINE`]
    /// characters, and the oldest lines are left out until the whole fits [`MAX_LOG_BYTES`].
    #[must_use]
    pub fn tail(lines: impl IntoIterator<Item = String>, keep: usize) -> Self {
        Self::tail_within(lines, keep, MAX_LOG_BYTES)
    }

    /// [`LogsAnswer::tail`] within `max_bytes` (at most [`MAX_LOG_BYTES`]): a group's member
    /// gets its share of the bound before its lines join the others'.
    #[must_use]
    pub fn tail_within(
        lines: impl IntoIterator<Item = String>,
        keep: usize,
        max_bytes: usize,
    ) -> Self {
        let max_bytes = max_bytes.min(MAX_LOG_BYTES);
        let keep = keep.min(MAX_LOG_LINES);
        let mut kept: VecDeque<String> = VecDeque::with_capacity(keep.min(256));
        let mut truncated = false;
        for line in lines {
            if kept.len() == keep {
                truncated = true;
                if kept.pop_front().is_none() {
                    continue;
                }
            }
            kept.push_back(line);
        }
        let mut clean: VecDeque<String> = kept
            .into_iter()
            .map(|line| {
                let line = redact::url(line.trim_end_matches('\r'));
                match line.char_indices().nth(MAX_LOG_LINE) {
                    Some((cut, _)) => {
                        truncated = true;
                        line[..cut].to_owned()
                    }
                    None => line,
                }
            })
            .collect();
        let mut bytes: usize = clean.iter().map(String::len).sum();
        while bytes > max_bytes {
            let Some(oldest) = clean.pop_front() else {
                break;
            };
            bytes -= oldest.len();
            truncated = true;
        }
        Self {
            lines: clean.into(),
            truncated,
        }
    }
}

/// How many lines `logs` was asked for: `{ "lines": n }` with `n` from 1 up (more than
/// [`MAX_LOG_LINES`] is [`MAX_LOG_LINES`]); [`DEFAULT_LOG_LINES`] without arguments.
///
/// # Errors
/// [`ActError::Invalid`] for arguments that are not an object or a `lines` that is not a whole
/// number from 1 up.
pub fn log_lines(args: &Value) -> Result<usize, ActError> {
    let lines = match args {
        Value::Null => return Ok(DEFAULT_LOG_LINES),
        Value::Object(map) => match map.get("lines") {
            None | Some(Value::Null) => return Ok(DEFAULT_LOG_LINES),
            Some(lines) => lines,
        },
        _ => return Err(ActError::Invalid("the arguments are an object".into())),
    };
    match lines.as_u64() {
        Some(n) if n >= 1 => Ok(usize::try_from(n).map_or(MAX_LOG_LINES, |n| n.min(MAX_LOG_LINES))),
        _ => Err(ActError::Invalid(format!(
            "`lines` is a whole number from 1 to {MAX_LOG_LINES}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{Effect, Verb};

    #[test]
    fn verbs_round_trip_by_name_and_only_two_are_read_only() {
        for verb in Verb::ALL {
            assert_eq!(Verb::parse(verb.as_str()), Some(*verb));
            let json = serde_json::to_string(verb).unwrap();
            assert_eq!(json, format!("\"{}\"", verb.as_str()));
        }
        assert_eq!(Verb::parse("delete"), None);
        let read_only: Vec<_> = Verb::ALL.iter().filter(|v| v.read_only()).collect();
        assert_eq!(read_only, vec![&Verb::Status, &Verb::Logs]);
    }

    #[test]
    fn the_default_effect_is_no_change() {
        assert_eq!(Effect::default(), Effect::None);
        assert_eq!(serde_json::to_string(&Effect::None).unwrap(), "\"none\"");
    }

    #[test]
    fn an_offer_names_only_known_verbs_of_kinds_and_says_what_the_owner_allows() {
        use super::InPlaceOffer;

        let wire = serde_json::json!({
            "allows": "read",
            "verbs": {
                "container": ["status", "logs", "teleport"],
                "Not A Kind": ["status"],
                "unit": ["exec"],
            },
        });
        let offer = serde_json::from_value::<InPlaceOffer>(wire)
            .unwrap()
            .bounded();
        assert_eq!(offer.allows, "read");
        assert_eq!(
            offer.verbs(crate::kinds::CONTAINER),
            vec![Verb::Status, Verb::Logs]
        );
        // A verb this side does not know, a malformed kind and a kind left with nothing are dropped.
        assert_eq!(offer.verbs.len(), 1, "{offer:?}");
        assert!(offer.offers("container", Verb::Logs));
        assert!(!offer.offers("container", Verb::Stop));
        assert!(!offer.offers("unit", Verb::Status));
        // What the owner allows is one of three words, or nothing.
        let odd = InPlaceOffer {
            allows: "everything".into(),
            ..InPlaceOffer::default()
        };
        assert_eq!(odd.bounded().allows, "");
    }

    /// `unlogged` is said only when true, read as false from a place that never says it, and kept
    /// only with `control` (it explains why changes are missing).
    #[test]
    fn unlogged_is_said_only_when_true_and_kept_only_with_control() {
        use super::InPlaceOffer;

        let said = |allows: &str| InPlaceOffer {
            allows: allows.into(),
            unlogged: true,
            ..InPlaceOffer::default()
        };
        assert_eq!(
            serde_json::to_value(said("control")).unwrap(),
            serde_json::json!({ "allows": "control", "verbs": {}, "unlogged": true })
        );
        assert_eq!(
            serde_json::to_value(InPlaceOffer::default()).unwrap(),
            serde_json::json!({ "verbs": {} }),
            "left out when false"
        );
        let older: InPlaceOffer =
            serde_json::from_value(serde_json::json!({ "allows": "control", "verbs": {} }))
                .unwrap();
        assert!(!older.unlogged);
        assert!(said("control").bounded().unlogged);
        assert!(!said("read").bounded().unlogged);
        assert!(!said("off").bounded().unlogged);
        assert!(!said("").bounded().unlogged);
    }

    /// Spec 025 decision 14: `unsigned` is said only when true, read as false from a place that
    /// never says it, and kept only when the owner allows something (it explains why nothing is
    /// offered).
    #[test]
    fn unsigned_is_said_only_when_true_and_kept_only_when_something_is_allowed() {
        use super::InPlaceOffer;

        let said = |allows: &str| InPlaceOffer {
            allows: allows.into(),
            unsigned: true,
            ..InPlaceOffer::default()
        };
        assert_eq!(
            serde_json::to_value(said("read")).unwrap(),
            serde_json::json!({ "allows": "read", "verbs": {}, "unsigned": true })
        );
        let older: InPlaceOffer =
            serde_json::from_value(serde_json::json!({ "allows": "control", "verbs": {} }))
                .unwrap();
        assert!(!older.unsigned);
        assert!(said("control").bounded().unsigned);
        assert!(said("read").bounded().unsigned);
        assert!(!said("off").bounded().unsigned);
        assert!(!said("").bounded().unsigned);
    }

    mod in_place {
        use std::sync::Arc;

        use async_trait::async_trait;
        use serde_json::{Value, json};

        use crate::adopt::{
            ALIASES_COMMAND, ActAnswer, ActError, Alias, AliasError, AliasMap, DEFAULT_LOG_LINES,
            IN_PLACE, InPlace, InPlaceSet, LogsAnswer, MAX_ALIASES, MAX_LOG_BYTES, MAX_LOG_LINE,
            MAX_LOG_LINES, MemberState, StatusAnswer, Verb, log_lines,
        };
        use crate::inventory::State;

        fn alias(resource: &str, kind: &str, native: &str) -> Alias {
            Alias {
                resource: resource.into(),
                kind: kind.into(),
                native: native.into(),
            }
        }

        #[test]
        fn verbs_have_one_node_command_each_and_the_alias_command_is_no_verb() {
            for verb in IN_PLACE {
                let name = verb.command();
                assert!(name.starts_with("adopted."), "{name}");
                assert_eq!(Verb::from_command(&name), Some(*verb));
            }
            assert_eq!(Verb::Restart.command(), "adopted.restart");
            assert_eq!(Verb::from_command(ALIASES_COMMAND), None);
            assert_eq!(Verb::from_command("adopt.stop"), None);
            assert_eq!(Verb::from_command("restart"), None);
            // Exec and backup are not carried out in place by this spec's agent.
            assert!(!IN_PLACE.contains(&Verb::Exec) && !IN_PLACE.contains(&Verb::Backup));
        }

        #[test]
        fn an_alias_map_has_one_wire_shape_and_finds_its_entries() {
            let map = AliasMap::new(vec![
                alias("res_1", "container", "shop-web"),
                alias("res_2", "unit", "shop.service"),
            ])
            .unwrap();
            let wire = serde_json::to_value(&map).unwrap();
            assert_eq!(
                wire,
                json!({"aliases": [
                    {"resource": "res_1", "kind": "container", "native": "shop-web"},
                    {"resource": "res_2", "kind": "unit", "native": "shop.service"},
                ]})
            );
            let back: AliasMap = serde_json::from_value(wire).unwrap();
            assert_eq!(back, map);
            assert_eq!(map.lookup("res_2").unwrap().native, "shop.service");
            assert!(map.lookup("res_3").is_none());
            assert_eq!(map.len(), 2);
            assert!(AliasMap::default().is_empty());
            let empty: AliasMap = serde_json::from_value(json!({})).unwrap();
            assert!(empty.is_empty() && empty.validate().is_ok());
        }

        #[test]
        fn a_malformed_alias_map_is_refused_entry_by_entry() {
            let good = alias("res_1", "container", "shop-web");
            assert!(AliasMap::new(vec![good.clone()]).is_ok(), "control");
            let cases = [
                (alias("", "container", "x"), "resource"),
                (alias("res_1", "container", ""), "native"),
                (alias("res_1", "", "x"), "kind"),
                (alias("res_1", "Container", "x"), "kind"),
                (alias("res_1", "container", &"x".repeat(256)), "native"),
                (alias("res_1", "container", "a\nb"), "native"),
                (alias("res\u{7f}", "container", "x"), "resource"),
            ];
            for (bad, field) in cases {
                match AliasMap::new(vec![good.clone(), bad.clone()]) {
                    Err(AliasError::Field {
                        index: 1,
                        field: named,
                        ..
                    }) => assert_eq!(named, field, "{bad:?}"),
                    other => panic!("{bad:?}: {other:?}"),
                }
            }
            // The longest allowed field is fine.
            assert!(AliasMap::new(vec![alias("r", "container", &"x".repeat(255))]).is_ok());
            assert_eq!(
                AliasMap::new(vec![good.clone(), alias("res_1", "unit", "a.service")]),
                Err(AliasError::Duplicate { index: 1 })
            );
            let full: Vec<Alias> = (0..MAX_ALIASES)
                .map(|n| alias(&format!("res_{n}"), "container", "x"))
                .collect();
            assert!(
                AliasMap::new(full.clone()).is_ok(),
                "the bound itself is fine"
            );
            let mut over = full;
            over.push(alias("one_more", "container", "x"));
            assert_eq!(
                AliasMap::new(over),
                Err(AliasError::TooMany(MAX_ALIASES + 1))
            );
        }

        struct Fixed(&'static [&'static str], &'static str);

        #[async_trait]
        impl InPlace for Fixed {
            fn kinds(&self) -> Vec<&'static str> {
                self.0.to_vec()
            }
            fn verbs(&self, _kind: &str) -> Vec<Verb> {
                vec![Verb::Status]
            }
            async fn act(
                &self,
                _alias: &Alias,
                _verb: Verb,
                _args: &Value,
                _deadline: Option<std::time::Instant>,
            ) -> Result<Value, ActError> {
                Ok(json!(self.1))
            }
        }

        #[tokio::test]
        async fn the_first_provider_of_a_kind_keeps_it() {
            let set = InPlaceSet::new()
                .with(Arc::new(Fixed(&["container", "stack"], "engine")))
                .with(Arc::new(Fixed(&["container", "unit", "Bad Kind"], "other")));
            assert_eq!(set.kinds(), vec!["container", "stack", "unit"]);
            let x = alias("r", "container", "x");
            let who = set
                .provider("container")
                .unwrap()
                .act(&x, Verb::Status, &Value::Null, None)
                .await
                .unwrap();
            assert_eq!(who, json!("engine"));
            let who = set
                .provider("unit")
                .unwrap()
                .act(&x, Verb::Status, &Value::Null, None)
                .await
                .unwrap();
            assert_eq!(who, json!("other"));
            assert!(set.provider("site").is_none());
            assert_eq!(set.verbs("unit"), vec![Verb::Status]);
            assert_eq!(set.verbs("site"), [] as [crate::adopt::Verb; 0]);
            let merged = InPlaceSet::new()
                .with(Arc::new(Fixed(&["site"], "web")))
                .merge(set.clone());
            assert_eq!(merged.kinds(), vec!["container", "site", "stack", "unit"]);
            assert_eq!(set.kinds().len(), 3, "a clone is a copy");
            assert!(
                set.provider("unit")
                    .unwrap()
                    .unsupported("unit", Verb::Stop)
                    .contains("stop")
            );
        }

        #[test]
        fn a_set_offers_what_its_providers_do_of_what_the_owner_allows() {
            use crate::adopt::InPlaceOffer;

            let set = InPlaceSet::new().with(Arc::new(Fixed(&["container", "unit"], "engine")));
            let read = InPlaceOffer::of(&set, "read", &[Verb::Status, Verb::Logs]);
            assert_eq!(read.allows, "read");
            assert_eq!(read.verbs("container"), vec![Verb::Status]);
            assert_eq!(read.verbs("unit"), vec![Verb::Status]);
            // Nothing allowed: no kind is offered anything.
            let off = InPlaceOffer::of(&set, "off", &[]);
            assert!(off.verbs.is_empty(), "{off:?}");
            // A verb the providers cannot do is not offered, whatever the owner allows.
            let control = InPlaceOffer::of(&set, "control", IN_PLACE);
            assert!(!control.offers("container", Verb::Stop));
        }

        #[test]
        fn an_alias_names_one_inventory_key_or_none() {
            assert_eq!(
                alias("r", "unit", "shop.service").key().as_deref(),
                Some("unit:shop.service")
            );
            // A name the inventory would have rewritten cannot be matched to one item.
            assert_eq!(alias("r", "container", "a b").key(), None);
            assert_eq!(
                alias("r", "container", "a_b").key().as_deref(),
                Some("container:a_b")
            );
            assert_eq!(alias("r", "container", &"x".repeat(299)).key(), None);
            let x = alias("r", "container", "x");
            let item = crate::inventory::Item::new("container", "x", "x");
            assert_eq!(
                Fixed(&["container"], "engine").admit(&x, &item),
                Ok(()),
                "admitted by default"
            );
        }

        #[test]
        fn a_tail_within_a_share_keeps_the_newest_bytes() {
            let lines = (0..100).map(|n| format!("{n:03}{}", "x".repeat(97)));
            let share = LogsAnswer::tail_within(lines, 100, 1_000);
            assert_eq!(share.lines.len(), 10);
            assert!(share.truncated && share.lines[9].starts_with("099"));
            let all = LogsAnswer::tail_within(["a".to_owned()], 10, 1_000);
            assert!(!all.truncated, "control");
            // The share never exceeds the whole bound.
            let big = (0..MAX_LOG_LINES).map(|n| format!("{n:04}{}", "x".repeat(3_000)));
            let capped = LogsAnswer::tail_within(big, MAX_LOG_LINES, usize::MAX);
            assert!(capped.lines.iter().map(String::len).sum::<usize>() <= MAX_LOG_BYTES);
        }

        #[test]
        fn log_arguments_default_clamp_and_refuse() {
            assert_eq!(log_lines(&Value::Null).unwrap(), DEFAULT_LOG_LINES);
            assert_eq!(log_lines(&json!({})).unwrap(), DEFAULT_LOG_LINES);
            assert_eq!(log_lines(&json!({"lines": 50})).unwrap(), 50);
            assert_eq!(log_lines(&json!({"lines": 1})).unwrap(), 1);
            assert_eq!(log_lines(&json!({"lines": 5_000})).unwrap(), MAX_LOG_LINES);
            for bad in [
                json!({"lines": 0}),
                json!({"lines": -3}),
                json!({"lines": 2.5}),
                json!({"lines": "all"}),
                json!("lines"),
                json!([1]),
            ] {
                assert!(
                    matches!(log_lines(&bad), Err(ActError::Invalid(_))),
                    "{bad}"
                );
            }
        }

        #[test]
        fn a_log_tail_keeps_the_newest_lines_redacted_and_bounded() {
            let lines = (0..10).map(|n| format!("line {n}\r"));
            let tail = LogsAnswer::tail(lines, 3);
            assert_eq!(tail.lines, vec!["line 7", "line 8", "line 9"]);
            assert!(tail.truncated);
            let all = LogsAnswer::tail(["a".to_owned(), "b".to_owned()], 3);
            assert_eq!((all.lines.len(), all.truncated), (2, false), "control");
            // User-info of a URL never leaves; the host does (a known-good control).
            let tail = LogsAnswer::tail(["connect postgres://app:s3cr3t@db/x".to_owned()], 10);
            assert_eq!(tail.lines, vec!["connect postgres://***@db/x"]);
            assert!(!tail.lines[0].contains("s3cr3t") && tail.lines[0].contains("@db/x"));
            // A long line is cut by characters, not bytes.
            let long = "é".repeat(MAX_LOG_LINE + 10);
            let tail = LogsAnswer::tail([long], 10);
            assert_eq!(tail.lines[0].chars().count(), MAX_LOG_LINE);
            assert!(tail.truncated);
            // The whole answer fits the byte bound; the newest line survives.
            let big = (0..MAX_LOG_LINES).map(|n| format!("{n:04}{}", "x".repeat(3_000)));
            let tail = LogsAnswer::tail(big, MAX_LOG_LINES);
            let bytes: usize = tail.lines.iter().map(String::len).sum();
            assert!(bytes <= MAX_LOG_BYTES && tail.truncated);
            assert!(tail.lines.last().unwrap().starts_with("1999"));
            assert_eq!(
                LogsAnswer::tail(["x".to_owned()], 0).lines,
                [] as [String; 0]
            );
        }

        #[test]
        fn answers_have_one_wire_shape_each() {
            assert_eq!(
                serde_json::to_value(StatusAnswer::of(State::Running)).unwrap(),
                json!({"state": "running"})
            );
            let full = StatusAnswer {
                state: State::Stopped,
                since: Some("2026-11-13T10:00:00Z".into()),
                detail: Some("exit code 1".into()),
                members: vec![],
            };
            assert_eq!(
                serde_json::to_value(&full).unwrap(),
                json!({"state": "stopped", "since": "2026-11-13T10:00:00Z", "detail": "exit code 1"})
            );
            assert_eq!(
                serde_json::to_value(LogsAnswer::default()).unwrap(),
                json!({"lines": [], "truncated": false})
            );
            let group = ActAnswer {
                state: State::Failed,
                members: vec![MemberState {
                    name: "shop-web-1".into(),
                    service: Some("web".into()),
                    state: State::Running,
                    error: None,
                }],
            };
            assert_eq!(
                serde_json::to_value(&group).unwrap(),
                json!({"state": "failed", "members": [
                    {"name": "shop-web-1", "service": "web", "state": "running"}
                ]})
            );
            assert_eq!(
                serde_json::to_value(ActAnswer {
                    state: State::Running,
                    members: vec![]
                })
                .unwrap(),
                json!({"state": "running"})
            );
        }
    }
}
