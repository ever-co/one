//! The `notify` contract (spec 038 / H17 decision 1): the [`Notice`] every channel renders, the
//! [`NotifyChannel`] trait providers implement and the [`NotifyChannels`] registry they join, and the
//! event catalogue: each producing plugin declares an [`EventSpec`] per event type it emits in
//! [`NotifyEvents`], and keeps emitting its outbox events exactly as before (decision 2).
//!
//! A notice carries only the fields its `EventSpec` allow-lists (decision 3): templates interpolate
//! `{field}` over those fields and nothing else, and a template naming another field is refused
//! when the spec is registered.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

pub mod conformance;
pub mod http;
pub mod render;

/// The longest title a notice carries.
pub const TITLE_MAX: usize = 120;
/// The longest summary a notice carries.
pub const SUMMARY_MAX: usize = 500;
/// The most fields a notice carries.
pub const FIELDS_MAX: usize = 10;
/// The most links a notice carries (the console's deep link first).
pub const LINKS_MAX: usize = 3;

/// How serious a notice is, least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// For the record.
    Info,
    /// Something went well (a deploy succeeded, something recovered).
    Success,
    /// Something needs a look.
    Warning,
    /// Something is broken.
    Critical,
}

impl Severity {
    /// The severity's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }

    /// The severity named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "info" => Some(Self::Info),
            "success" => Some(Self::Success),
            "warning" => Some(Self::Warning),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// The event a producer appends to acknowledge an open condition (spec 038 decision 21):
/// `workspace_id`, `event_type` (the condition's, `alert.firing`) and the fields its notices are
/// told apart by (its [`EventSpec`]'s `dedupe_by`). The condition's repeats are held until it is
/// resolved, and a channel that tracks conditions ([`NotifyChannel::tracks_conditions`]) is sent a
/// notice of this type carrying the condition's last notice and its `dedupe_key`.
pub const ACKNOWLEDGED_EVENT: &str = "notify.acknowledged";

/// Whether a notice opens something that a later one resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeState {
    /// It opens a condition (`node.unreachable`) that a resolving event ends.
    Open,
    /// It resolves one (`node.reachable`).
    Resolved,
    /// Neither.
    None,
}

impl NoticeState {
    /// The state's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::None => "none",
        }
    }
}

/// A link a notice offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// What it opens ("View in Ever One").
    pub label: String,
    /// Where.
    pub url: String,
}

/// One labelled value of a notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    /// The label shown ("Environment").
    pub label: String,
    /// Its value, as text.
    pub value: String,
}

/// What every channel renders (decision 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// Derived from the outbox event's id, so a replay is a no-op.
    pub id: String,
    /// The event type (`deployment.failed`).
    pub event_type: String,
    /// Its category (`deployments`).
    pub category: String,
    /// How serious.
    pub severity: Severity,
    /// At most [`TITLE_MAX`] characters.
    pub title: String,
    /// Plain text, at most [`SUMMARY_MAX`] characters.
    pub summary: String,
    /// At most [`FIELDS_MAX`], from the event's allow-listed fields only.
    pub fields: Vec<Field>,
    /// At most [`LINKS_MAX`], the console's deep link first.
    pub links: Vec<Link>,
    /// The team the event belongs to.
    pub workspace: String,
    /// The project, when the event is inside one.
    pub project: Option<String>,
    /// The environment, when inside one.
    pub environment: Option<String>,
    /// The resource, when about one.
    pub resource: Option<String>,
    /// Who caused it (an account id), when someone did.
    pub actor: Option<String>,
    /// When it happened.
    #[serde(with = "time::serde::rfc3339")]
    pub occurred_at: OffsetDateTime,
    /// Repeats of the same condition share it (decision 21).
    pub dedupe_key: String,
    /// Notices sent together within the grouping window share it (decision 22).
    pub group_key: String,
    /// Whether it opens or resolves a condition.
    pub state: NoticeState,
    /// The event types it also stands for (spec 038): a rule or a preference that names one of them
    /// takes it as if it named the notice's own type. A scan's summary of the item events it did
    /// not tell one by one covers their types (spec 080). The router fills it from the event's
    /// `covers`, keeping only types the catalogue declares in the notice's own category.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covers: Vec<String>,
}

/// What a provider renders with besides the notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderCx {
    /// The product's name in text ("Ever One", or a self-hosted instance's name; R132).
    pub instance_name: String,
    /// The console's base URL, without a trailing slash.
    pub console_url: String,
}

/// What a provider sends: its own body, ready for [`NotifyChannel::send`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Payload {
    /// The body (a provider's JSON, or an email's `{subject, html, text}`).
    pub body: Value,
    /// The notice as plain text, for the delivery log and payload scans.
    pub text: String,
}

/// A channel's configuration with its secrets unsealed, for one send.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedConfig {
    /// The non-secret fields, as stored.
    pub config: Value,
    /// The secret fields ([`NotifyChannel::secret_fields`]), unsealed.
    pub secrets: BTreeMap<String, String>,
}

impl ResolvedConfig {
    /// A non-secret string field.
    #[must_use]
    pub fn text(&self, key: &str) -> Option<&str> {
        self.config.get(key).and_then(Value::as_str)
    }

    /// A secret field.
    #[must_use]
    pub fn secret(&self, key: &str) -> Option<&str> {
        self.secrets.get(key).map(String::as_str)
    }
}

/// What a send answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    /// The provider's status code, when it has one.
    pub status: Option<u16>,
    /// The provider's id for what it received, when it gives one.
    pub provider_ref: Option<String>,
}

/// Why a send failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotifyError {
    /// Try again: after `retry_after` when the provider said so.
    #[error("transient: {reason}")]
    Transient {
        /// What happened.
        reason: String,
        /// The provider's `Retry-After`.
        retry_after: Option<Duration>,
    },
    /// Trying again cannot help (a payload the provider refuses).
    #[error("permanent: {0}")]
    Permanent(String),
    /// The credentials are refused: the channel becomes failing.
    #[error("unauthorized")]
    Unauthorized,
    /// The destination is gone (a deleted webhook, a removed bot): the channel becomes failing.
    #[error("gone")]
    Gone,
}

/// How fast a channel may be sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    /// Sends allowed per `per`.
    pub sends: u32,
    /// The window.
    pub per: Duration,
}

impl Default for RateLimit {
    /// Five a second (decision 19).
    fn default() -> Self {
        Self {
            sends: 5,
            per: Duration::from_secs(1),
        }
    }
}

/// A channel provider (decision 1): one kind of destination (`slack`, `email`, `webhook`).
#[async_trait]
pub trait NotifyChannel: Send + Sync {
    /// The kind it provides (`slack`).
    fn kind(&self) -> &'static str;

    /// The configuration's JSON Schema, from which the console draws its form.
    fn config_schema(&self) -> Value;

    /// The configuration fields that are secrets: sealed at rest, never answered.
    fn secret_fields(&self) -> &'static [&'static str] {
        &[]
    }

    /// Checks a configuration (its secrets included) before it is saved.
    ///
    /// # Errors
    /// What is wrong with it, for the person.
    fn validate(&self, config: &ResolvedConfig) -> Result<(), String>;

    /// Renders one notice.
    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload;

    /// Renders several notices as one message (a digest, or a group).
    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload;

    /// Sends a rendered payload. `idempotency_key` is stable across retries of one delivery.
    ///
    /// # Errors
    /// [`NotifyError`].
    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        idempotency_key: &str,
    ) -> Result<Sent, NotifyError>;

    /// How fast it may be sent to.
    fn limits(&self) -> RateLimit {
        RateLimit::default()
    }

    /// Whether the destination tracks conditions itself (a paging service): each notice is sent to
    /// it alone, never grouped, in a burst's summary or in a digest, and never held for quiet
    /// hours; and the acknowledgement of a condition it was sent reaches it as a notice of type
    /// [`ACKNOWLEDGED_EVENT`].
    fn tracks_conditions(&self) -> bool {
        false
    }
}

/// Every channel provider (many plugins contribute).
#[derive(Clone, Default)]
pub struct NotifyChannels {
    inner: Arc<RwLock<Vec<Arc<dyn NotifyChannel>>>>,
    private_hosts: PrivateHosts,
}

impl ever_one_core::SingleProvider for NotifyChannels {
    type Provider = PrivateRanges;

    fn slot(&self) -> &ever_one_core::BoundSlot<PrivateRanges> {
        &self.private_hosts.0
    }

    /// The same providers (any plugin registers its own), with the ranges' `slot`.
    fn with_slot(&self, slot: ever_one_core::BoundSlot<PrivateRanges>) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            private_hosts: PrivateHosts(slot),
        }
    }
}

/// The address ranges an operator lets channels reach besides public addresses
/// (`notifications.private_hosts`, decision 4: a LAN chat or push server), in CIDR notation. The
/// `notifications` plugin sets them at init; a provider reads them when it checks and sends, so the
/// order plugins start in does not matter. A single-provider slot: a provider's copy reads them and
/// cannot widen them.
#[derive(Clone, Default)]
pub struct PrivateHosts(ever_one_core::BoundSlot<PrivateRanges>);

/// The ranges [`PrivateHosts`] holds, which the `notifications` plugin provides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivateRanges(pub Vec<String>);

impl std::fmt::Debug for PrivateHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PrivateHosts").field(&self.get()).finish()
    }
}

impl PrivateHosts {
    /// Replaces the ranges.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide them; the ranges are unchanged.
    pub fn set(&self, ranges: Vec<String>) -> Result<(), ever_one_core::OneError> {
        self.0.install(Arc::new(PrivateRanges(ranges)))
    }

    /// The ranges (empty by default).
    #[must_use]
    pub fn get(&self) -> Vec<String> {
        self.0
            .get()
            .map(|ranges| ranges.0.clone())
            .unwrap_or_default()
    }
}

impl std::fmt::Debug for NotifyChannels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyChannels")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl NotifyChannels {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider, replacing one of the same kind.
    pub fn register(&self, channel: Arc<dyn NotifyChannel>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|c| c.kind() != channel.kind());
        list.push(channel);
    }

    /// The provider of `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn NotifyChannel>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|c| c.kind() == kind)
            .cloned()
    }

    /// The operator's private address ranges, shared with every holder of this registry.
    #[must_use]
    pub fn private_hosts(&self) -> PrivateHosts {
        self.private_hosts.clone()
    }

    /// Every kind provided, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        let mut kinds: Vec<&'static str> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|c| c.kind())
            .collect();
        kinds.sort_unstable();
        kinds
    }
}

/// One event type's declaration (decision 1): how its notices read, which of its fields they may
/// carry, and how repeats and resolutions are recognised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSpec {
    /// The outbox event type (`deployment.failed`).
    pub event_type: &'static str,
    /// Its category (`deployments`).
    pub category: &'static str,
    /// Its severity unless something below overrides it.
    pub default_severity: Severity,
    /// Its severity in an environment of kind `production`, when different (decision 10:
    /// `deployment.failed` is critical there, else a warning).
    pub production_severity: Option<Severity>,
    /// A field of the event naming its severity (an alert rule's), when it carries one.
    pub severity_field: Option<&'static str>,
    /// The title, `{field}` placeholders over [`EventSpec::fields`].
    pub title: &'static str,
    /// The summary, the same way.
    pub summary: &'static str,
    /// The console path the notice links to (`/projects/{project}/deployments/{deployment_id}`).
    /// Each value is percent-encoded as one path segment; a value that is missing, empty, `.` or
    /// `..` leaves the notice without a link ([`render::interpolate_link`]).
    pub link: Option<&'static str>,
    /// The allow-list: `(field, label)`. A notice carries these fields and no other.
    pub fields: &'static [(&'static str, &'static str)],
    /// Whether the default rules send it.
    pub default_on: bool,
    /// The event type that resolves this one (`node.reachable` for `node.unreachable`).
    pub resolved_by: Option<&'static str>,
    /// The fields that tell one subject's repeats from another's (`["node_id"]`).
    pub dedupe_by: &'static [&'static str],
    /// A boolean field of the event's data that, when it is `true`, makes the event write no notice
    /// at all ([`EventSpec::quiet`]): `Some("quiet")` for discovery's events, which a place's first
    /// scan, a probe's first look and a crowded scan keep quiet (spec 080 scenario 4). The field is
    /// read, never shown, so it need not be allow-listed. A field that is missing, `false` or
    /// anything but the boolean `true` notifies: a producer that forgets it tells rather than
    /// hides. One plain field name ([`SpecError::BadQuietWhen`]). Every literal names it; `None`
    /// notifies each event as declared.
    pub quiet_when: Option<&'static str>,
    /// The permission a member needs across the team, besides being named by a rule's channel, to
    /// receive the notice in their inbox or by email: `Some("discovery:read")` for what a scan
    /// found, which names a team's containers and services. Checked the way a project's notice
    /// checks `projects:read` (decision 12): a member without it is skipped. A chat or webhook
    /// channel is checked for nothing: it receives what its rule sends.
    ///
    /// - It is checked on the empty scope, across the team: right for a token only a role grants
    ///   (`discovery:read`). A token a role binding may grant on a project or a target is never
    ///   met by such a binding here, so it fails closed.
    /// - A `resource:verb` token ([`SpecError::BadReadPermission`]).
    /// - Every literal names it; `None` adds no check, so a notice about no project reaches every
    ///   member its channel names, guests included.
    pub read_permission: Option<&'static str>,
}

/// Why an [`EventSpec`] is refused at registration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    /// A template names a field the spec does not allow.
    #[error("`{event_type}`: `{{{field}}}` is not one of its allow-listed fields")]
    UnknownPlaceholder {
        /// The event type.
        event_type: String,
        /// The field named.
        field: String,
    },
    /// A dedupe field is not allow-listed.
    #[error("`{event_type}`: dedupe field `{field}` is not one of its allow-listed fields")]
    UnknownDedupe {
        /// The event type.
        event_type: String,
        /// The field.
        field: String,
    },
    /// `quiet_when` is not one plain field name: empty, or a path (`a.b`) the data is never read
    /// by, which would never be quiet.
    #[error("`{event_type}`: `quiet_when` `{field}` is not one field name")]
    BadQuietWhen {
        /// The event type.
        event_type: String,
        /// The value given.
        field: String,
    },
    /// `read_permission` is not a `resource:verb` token, which no member would hold.
    #[error("`{event_type}`: `read_permission` `{permission}` is not a `resource:verb` token")]
    BadReadPermission {
        /// The event type.
        event_type: String,
        /// The value given.
        permission: String,
    },
}

impl EventSpec {
    /// Checks that every template and dedupe field names only allow-listed fields, that
    /// `quiet_when` is one field name and that `read_permission` is a `resource:verb` token.
    ///
    /// # Errors
    /// [`SpecError`] naming the first offending field.
    pub fn check(&self) -> Result<(), SpecError> {
        if let Some(field) = self.quiet_when
            && (field.is_empty() || field.contains('.') || field.trim() != field)
        {
            return Err(SpecError::BadQuietWhen {
                event_type: self.event_type.to_owned(),
                field: field.to_owned(),
            });
        }
        if let Some(permission) = self.read_permission
            && !permission.split_once(':').is_some_and(|(resource, verb)| {
                !resource.is_empty()
                    && !verb.is_empty()
                    && !permission.contains(char::is_whitespace)
            })
        {
            return Err(SpecError::BadReadPermission {
                event_type: self.event_type.to_owned(),
                permission: permission.to_owned(),
            });
        }
        let allowed: Vec<&str> = self.fields.iter().map(|(field, _)| *field).collect();
        for template in [Some(self.title), Some(self.summary), self.link]
            .into_iter()
            .flatten()
        {
            for field in render::placeholders(template) {
                if !allowed.contains(&field) && !render::SUBJECT_FIELDS.contains(&field) {
                    return Err(SpecError::UnknownPlaceholder {
                        event_type: self.event_type.to_owned(),
                        field: field.to_owned(),
                    });
                }
            }
        }
        for field in self.dedupe_by {
            if !allowed.contains(field) && !render::SUBJECT_FIELDS.contains(field) {
                return Err(SpecError::UnknownDedupe {
                    event_type: self.event_type.to_owned(),
                    field: (*field).to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Whether an event with `data` writes no notice: its [`EventSpec::quiet_when`] field is the
    /// boolean `true`. Missing, `false` or any other value notifies.
    #[must_use]
    pub fn quiet(&self, data: &Value) -> bool {
        self.quiet_when
            .is_some_and(|field| data.get(field).and_then(Value::as_bool) == Some(true))
    }
}

/// The event catalogue: every declared [`EventSpec`] (decision 11: only declared events can be
/// routed, so the console never offers an event that cannot fire).
#[derive(Clone, Default)]
pub struct NotifyEvents {
    inner: Arc<RwLock<BTreeMap<&'static str, EventSpec>>>,
}

impl std::fmt::Debug for NotifyEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyEvents")
            .field("events", &self.len())
            .finish()
    }
}

impl NotifyEvents {
    /// An empty catalogue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares an event type, replacing an earlier declaration of it.
    ///
    /// # Errors
    /// [`SpecError`] when a template or dedupe field names a field the spec does not allow.
    pub fn register(&self, spec: EventSpec) -> Result<(), SpecError> {
        spec.check()?;
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(spec.event_type, spec);
        Ok(())
    }

    /// The declaration of `event_type`.
    #[must_use]
    pub fn get(&self, event_type: &str) -> Option<EventSpec> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(event_type)
            .cloned()
    }

    /// The declaration whose condition `event_type` resolves (`node.unreachable` for
    /// `node.reachable`).
    #[must_use]
    pub fn opener_of(&self, event_type: &str) -> Option<EventSpec> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .find(|s| s.resolved_by == Some(event_type))
            .cloned()
    }

    /// Every declaration, by event type.
    #[must_use]
    pub fn all(&self) -> Vec<EventSpec> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Whether `event_type` is declared.
    #[must_use]
    pub fn contains(&self, event_type: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(event_type)
    }

    /// How many are declared.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether none are.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// An outbox event as the router hands it to [`Notice::from_event`].
#[derive(Debug, Clone, Copy)]
pub struct EventFacts<'a> {
    /// The outbox event's id: the notice's id derives from it.
    pub event_id: &'a str,
    /// Its type.
    pub event_type: &'a str,
    /// Its data.
    pub data: &'a Value,
    /// Its team.
    pub workspace: &'a str,
    /// When it happened.
    pub occurred_at: OffsetDateTime,
}

impl Notice {
    /// Builds the notice of an event from its declaration, carrying only allow-listed fields.
    /// `opener` is the declaration this event resolves, when it resolves one: the two share a
    /// dedupe key, so a resolution reaches the channels its condition did.
    #[must_use]
    pub fn from_event(
        spec: &EventSpec,
        opener: Option<&EventSpec>,
        facts: EventFacts<'_>,
        cx: &RenderCx,
    ) -> Self {
        let values = render::allowed_values(spec, facts.data);
        let subject = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| facts.data.get(*k).and_then(render::scalar_text))
        };
        let project = subject(&["project_id", "project"]);
        let environment = subject(&["environment_id", "environment"]);
        let resource = subject(&["resource_id", "resource"]);
        let actor = subject(&["actor_id", "account_id", "actor"]);
        let mut known = values.clone();
        for (key, value) in [
            ("project", &project),
            ("environment", &environment),
            ("resource", &resource),
        ] {
            if let Some(value) = value {
                known.entry(key.to_owned()).or_insert_with(|| value.clone());
            }
        }
        let severity = spec
            .severity_field
            .and_then(|f| values.get(f))
            .and_then(|s| Severity::parse(s))
            .or_else(|| {
                let production = ["environment_kind", "env_kind"]
                    .iter()
                    .any(|k| facts.data.get(*k).and_then(Value::as_str) == Some("production"));
                spec.production_severity.filter(|_| production)
            })
            .unwrap_or(spec.default_severity);
        let fields = spec
            .fields
            .iter()
            .filter_map(|(field, label)| {
                values.get(*field).map(|value| Field {
                    label: (*label).to_owned(),
                    value: render::truncate(value, 200),
                })
            })
            .take(FIELDS_MAX)
            .collect();
        let mut links = Vec::new();
        if let Some(path) = spec
            .link
            .and_then(|path| render::interpolate_link(path, &known))
        {
            links.push(Link {
                label: format!("View in {}", cx.instance_name),
                url: format!("{}{path}", cx.console_url),
            });
        }
        let family = opener.map_or(spec.event_type, |o| o.event_type);
        let dedupe_fields = opener.map_or(spec.dedupe_by, |o| o.dedupe_by);
        let mut dedupe_key = format!("{}:{family}", facts.workspace);
        for field in dedupe_fields {
            dedupe_key.push(':');
            dedupe_key.push_str(known.get(*field).map_or("", String::as_str));
        }
        let state = if opener.is_some() {
            NoticeState::Resolved
        } else if spec.resolved_by.is_some() {
            NoticeState::Open
        } else {
            NoticeState::None
        };
        Self {
            id: format!("ntc_{}", facts.event_id),
            event_type: facts.event_type.to_owned(),
            category: spec.category.to_owned(),
            severity,
            title: render::truncate(&render::interpolate(spec.title, &known), TITLE_MAX),
            summary: render::truncate(&render::interpolate(spec.summary, &known), SUMMARY_MAX),
            fields,
            links,
            workspace: facts.workspace.to_owned(),
            project,
            environment,
            resource,
            actor,
            occurred_at: facts.occurred_at,
            dedupe_key,
            group_key: format!("{}:{family}", facts.workspace),
            state,
            covers: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use serde_json::json;
    use time::macros::datetime;

    use super::*;

    const FAILED: EventSpec = EventSpec {
        event_type: "deployment.failed",
        category: "deployments",
        default_severity: Severity::Warning,
        production_severity: Some(Severity::Critical),
        severity_field: None,
        title: "Deployment of {resource_name} failed",
        summary: "{reason}",
        link: Some("/projects/{project}/deployments/{deployment_id}"),
        fields: &[
            ("resource_name", "Resource"),
            ("environment_name", "Environment"),
            ("reason", "Reason"),
            ("deployment_id", "Deployment"),
        ],
        default_on: true,
        resolved_by: None,
        dedupe_by: &["resource"],
        quiet_when: None,
        read_permission: None,
    };

    const UNREACHABLE: EventSpec = EventSpec {
        event_type: "node.unreachable",
        category: "nodes",
        default_severity: Severity::Critical,
        production_severity: None,
        severity_field: None,
        title: "{node_name} is unreachable",
        summary: "",
        link: None,
        fields: &[("node_name", "Node"), ("node_id", "Node id")],
        default_on: true,
        resolved_by: Some("node.reachable"),
        dedupe_by: &["node_id"],
        quiet_when: None,
        read_permission: None,
    };

    const REACHABLE: EventSpec = EventSpec {
        event_type: "node.reachable",
        category: "nodes",
        default_severity: Severity::Success,
        production_severity: None,
        severity_field: None,
        title: "{node_name} is reachable again",
        summary: "",
        link: None,
        fields: &[("node_name", "Node"), ("node_id", "Node id")],
        default_on: true,
        resolved_by: None,
        dedupe_by: &["node_id"],
        quiet_when: None,
        read_permission: None,
    };

    fn cx() -> RenderCx {
        RenderCx {
            instance_name: "Ever One".into(),
            console_url: "https://app.example.test".into(),
        }
    }

    fn facts<'a>(event_type: &'a str, data: &'a Value) -> EventFacts<'a> {
        EventFacts {
            event_id: "evt_1",
            event_type,
            data,
            workspace: "ws_1",
            occurred_at: datetime!(2026-11-23 10:00 UTC),
        }
    }

    /// Only the `notifications` plugin's copy sets the operator's private ranges; a provider's copy
    /// reads them and cannot widen them.
    #[test]
    fn only_the_notifications_copy_sets_the_private_ranges() {
        use ever_one_core::SingleProvider as _;
        let root = NotifyChannels::new();
        let notifications = root.bound_as_provider("notifications").unwrap();
        let chat = root.bound_to("notify-chat").unwrap();
        let read_early = chat.private_hosts();
        notifications
            .private_hosts()
            .set(vec!["10.0.0.0/24".into()])
            .unwrap();
        let refused = chat
            .private_hosts()
            .set(vec!["0.0.0.0/0".into()])
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`notify-chat`"),
            "{refused}"
        );
        for hosts in [
            root.private_hosts(),
            chat.private_hosts(),
            read_early,
            notifications.private_hosts(),
        ] {
            assert_eq!(hosts.get(), vec!["10.0.0.0/24".to_owned()]);
        }
    }

    #[test]
    fn a_notice_carries_only_allow_listed_fields() {
        let data = json!({
            "resource_name": "web", "reason": "the health check failed",
            "deployment_id": "dpl_1", "project_id": "prj_1", "resource_id": "res_1",
            "environment_kind": "production", "environment_name": "production",
            "secret_value": "s3cr3t-planted", "log_body": "planted log line",
        });
        let notice = Notice::from_event(&FAILED, None, facts("deployment.failed", &data), &cx());
        assert_eq!(notice.title, "Deployment of web failed");
        assert_eq!(notice.summary, "the health check failed");
        assert_eq!(notice.severity, Severity::Critical, "production");
        assert_eq!(
            notice.links[0].url,
            "https://app.example.test/projects/prj_1/deployments/dpl_1"
        );
        assert_eq!(notice.links[0].label, "View in Ever One");
        let text = serde_json::to_string(&notice).unwrap();
        assert!(!text.contains("s3cr3t-planted") && !text.contains("planted log line"));
        assert_eq!(notice.id, "ntc_evt_1");
        assert_eq!(notice.dedupe_key, "ws_1:deployment.failed:res_1");
        assert_eq!(notice.state, NoticeState::None);

        // Outside production it is a warning.
        let staging = json!({ "resource_name": "web", "environment_kind": "preview" });
        let notice = Notice::from_event(&FAILED, None, facts("deployment.failed", &staging), &cx());
        assert_eq!(notice.severity, Severity::Warning);
    }

    #[test]
    fn a_resolution_shares_its_conditions_dedupe_key() {
        let events = NotifyEvents::new();
        events.register(UNREACHABLE).unwrap();
        events.register(REACHABLE).unwrap();
        let data = json!({ "node_name": "n1", "node_id": "nod_1" });
        let open = Notice::from_event(&UNREACHABLE, None, facts("node.unreachable", &data), &cx());
        let opener = events.opener_of("node.reachable").unwrap();
        let resolved = Notice::from_event(
            &REACHABLE,
            Some(&opener),
            facts("node.reachable", &data),
            &cx(),
        );
        assert_eq!(open.state, NoticeState::Open);
        assert_eq!(resolved.state, NoticeState::Resolved);
        assert_eq!(open.dedupe_key, resolved.dedupe_key);
        assert_eq!(open.dedupe_key, "ws_1:node.unreachable:nod_1");
    }

    #[test]
    fn a_template_naming_another_field_is_refused() {
        let leaky = EventSpec {
            summary: "{database_password}",
            ..FAILED
        };
        assert_eq!(
            NotifyEvents::new().register(leaky),
            Err(SpecError::UnknownPlaceholder {
                event_type: "deployment.failed".into(),
                field: "database_password".into()
            })
        );
        let bad_dedupe = EventSpec {
            dedupe_by: &["token"],
            ..FAILED
        };
        assert!(matches!(
            bad_dedupe.check(),
            Err(SpecError::UnknownDedupe { .. })
        ));
    }

    /// Spec 080: a declaration that names a `quiet_when` field writes no notice when that field is
    /// the boolean `true`, and notifies when it is `false`, missing or anything else. A declaration
    /// without one is never quiet (the control).
    #[test]
    fn only_a_true_quiet_when_field_silences_an_event() {
        let found = EventSpec {
            quiet_when: Some("first_scan"),
            ..FAILED
        };
        assert!(found.quiet(&json!({ "first_scan": true })));
        for data in [
            json!({ "first_scan": false }),
            json!({}),
            json!({ "first_scan": "true" }),
            json!({ "first_scan": 1 }),
            json!({ "first_scan": null }),
        ] {
            assert!(!found.quiet(&data), "{data}");
        }
        assert!(
            !FAILED.quiet(&json!({ "first_scan": true })),
            "without `quiet_when`, the same data notifies"
        );
    }

    /// A `quiet_when` that is not one plain field name, or a `read_permission` that is not a
    /// `resource:verb` token, is refused at registration rather than meaning "never quiet" or
    /// "nobody is told". The control: the values discovery declares register.
    #[test]
    fn a_bad_quiet_when_or_read_permission_is_refused() {
        for field in ["", "scan.quiet", " quiet"] {
            let spec = EventSpec {
                quiet_when: Some(field),
                ..FAILED
            };
            assert_eq!(
                NotifyEvents::new().register(spec),
                Err(SpecError::BadQuietWhen {
                    event_type: "deployment.failed".into(),
                    field: field.into()
                }),
                "{field:?}"
            );
        }
        for permission in ["discovery", ":read", "discovery:", "discovery: read"] {
            let spec = EventSpec {
                read_permission: Some(permission),
                ..FAILED
            };
            assert_eq!(
                NotifyEvents::new().register(spec),
                Err(SpecError::BadReadPermission {
                    event_type: "deployment.failed".into(),
                    permission: permission.into()
                }),
                "{permission:?}"
            );
        }
        let good = EventSpec {
            quiet_when: Some("quiet"),
            read_permission: Some("discovery:read"),
            ..FAILED
        };
        assert_eq!(NotifyEvents::new().register(good), Ok(()));
    }

    /// An id put into the notice's link stays one path segment.
    #[test]
    fn a_link_encodes_the_values_it_carries() {
        let data = json!({ "resource_name": "web", "deployment_id": "dpl 1/../x?y#z",
                           "project_id": "prj_1" });
        let notice = Notice::from_event(&FAILED, None, facts("deployment.failed", &data), &cx());
        assert_eq!(
            notice.links[0].url,
            "https://app.example.test/projects/prj_1/deployments/dpl%201%2F..%2Fx%3Fy%23z"
        );
        assert_eq!(notice.title, "Deployment of web failed");
        // An id of `..` would open the project's page.
        let data = json!({ "resource_name": "web", "deployment_id": "..", "project_id": "prj_1" });
        let notice = Notice::from_event(&FAILED, None, facts("deployment.failed", &data), &cx());
        assert!(notice.links.is_empty(), "{:?}", notice.links);
        assert_eq!(notice.title, "Deployment of web failed", "the rest is told");
    }

    #[test]
    fn long_text_is_cut_to_its_limits() {
        let data = json!({ "resource_name": "w".repeat(300), "reason": "r".repeat(900) });
        let notice = Notice::from_event(&FAILED, None, facts("deployment.failed", &data), &cx());
        assert!(notice.title.chars().count() <= TITLE_MAX);
        assert!(notice.summary.chars().count() <= SUMMARY_MAX);
        assert!(notice.fields.len() <= FIELDS_MAX);
    }

    #[test]
    fn severities_order_and_parse() {
        assert!(Severity::Critical > Severity::Warning && Severity::Warning > Severity::Success);
        for s in [
            Severity::Info,
            Severity::Success,
            Severity::Warning,
            Severity::Critical,
        ] {
            assert_eq!(Severity::parse(s.as_str()), Some(s));
        }
        assert_eq!(Severity::parse("fatal"), None);
    }
}
