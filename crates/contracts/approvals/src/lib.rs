//! Versioned requests for a person's decision (spec 090 / H69).
//!
//! A plugin registers its kinds at startup. Only One's approvals plugin writes
//! decisions. A grant requires consuming the exact reviewed version before
//! applying the effect. Each plugin retains its own database role.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{AccountId, BoundSlot, KeyedNames, KeyedSlot, OneError, WorkspaceId};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sqlx::{Postgres, Transaction};

/// The pre-existing deployment approval kind. Its rules and action names remain with H23.
pub const ENVIRONMENT: &str = "environment.action";

/// Immutable inputs to a decision, assembled by the trusted program.
#[derive(Clone, Serialize)]
pub struct Question {
    /// Registered kind, never an action supplied by an app.
    pub kind: String,
    /// Workspace which owns the resource.
    pub workspace: WorkspaceId,
    /// Real environment id for project and environment permissions.
    pub environment: String,
    /// Stable identity of the affected object across releases.
    pub subject: String,
    /// Account asking when a person asks. A release program is a distinct actor.
    pub requester: Option<AccountId>,
    /// Program to wake on a decision.
    pub program: Option<String>,
    /// Exact release or plan digest, independent of the question.
    pub bound_to: String,
    /// Validated fields a person reviews, without credentials.
    pub payload: Value,
    /// Evidence supplied by the platform.
    pub facts: Value,
    /// Separate and explicitly untrusted statements from the asker.
    pub claims: Value,
}

/// Authorization and presentation for a particular validated question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Required permission scoped to the question's environment.
    pub permission: &'static str,
    /// Short, plain description from the kind.
    pub title: String,
    /// Degree of change used for review.
    pub effect: Effect,
    /// Whether a reviewer can request another version.
    pub changes: bool,
}

/// What approving an operation can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    /// Data can be read.
    Read,
    /// May change state or grant access.
    Write,
    /// Data could be lost.
    Destructive,
}

/// A kind owns its payload shape, effect and the rule for the person who answers.
pub trait ApprovalKind: Send + Sync {
    /// The stable registry name.
    fn id(&self) -> &'static str;
    /// Validate the complete payload and determine the rule.
    ///
    /// # Errors
    /// Invalid or incomplete inputs, including unsupported effects.
    fn review(&self, payload: &Value) -> Result<Rule, OneError>;

    /// Whether an edit can only reduce the requested effect. Denied by default.
    fn narrower(&self, _old: &Value, _new: &Value) -> bool {
        false
    }
}

/// A canonical digest of a JSON value, independent of map order at the database boundary.
///
/// # Errors
/// A value the JSON serializer cannot represent.
pub fn digest(value: &Value) -> Result<String, OneError> {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    let bytes = serde_json::to_vec(&sorted).map_err(OneError::invalid)?;
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
}

/// Only lowercase SHA-256 digests can be used as release pins.
#[must_use]
pub fn pinned(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

impl Question {
    /// The hash of the review, including who asked, what was shown and where it applies.
    /// The independent release digest is compared separately at consumption.
    ///
    /// # Errors
    /// An incomplete, unbounded or incorrectly scoped question.
    pub fn hash(&self) -> Result<String, OneError> {
        let small = |s: &str| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
        let object = |v: &Value, limit| v.is_object() && v.to_string().len() <= limit;
        if !small(&self.kind)
            || self.kind == ENVIRONMENT
            || !small(&self.environment)
            || !small(&self.subject)
            || self.program.as_deref().is_some_and(|s| !small(s))
            || (self.requester.is_none() && self.program.is_none())
            || !pinned(&self.bound_to)
            || !object(&self.payload, 65_536)
            || !object(&self.facts, 65_536)
            || !object(&self.claims, 8192)
        {
            return Err(OneError::invalid(
                "invalid approval question or release digest",
            ));
        }
        let mut data = serde_json::to_value(self).map_err(OneError::invalid)?;
        data["bound_to"] = Value::Null;
        digest(&data)
    }
}

/// The request and exact version that a person may answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ticket {
    /// One request, scoped to the question's workspace.
    pub id: String,
    /// Monotonically increasing version.
    pub version: i32,
    /// Digest of the question at that version.
    pub payload_hash: String,
}

/// Whether to perform the effect in the caller's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consumption {
    /// Authority for one effect with this exact question and release.
    Granted,
    /// No grant. Do not apply the effect.
    Denied,
}

/// Transactional interface to the shared approval record.
#[async_trait]
pub trait Approvals: Send + Sync {
    /// Open a question using the approval service's own database role. Callers
    /// with a different schema must never pass their connection to this service.
    ///
    /// # Errors
    /// Invalid question or failure to commit the record.
    async fn open(&self, question: &Question) -> Result<Ticket, OneError>;

    /// Check the exact question for a private preflight without spending or
    /// invalidating the grant. This never authorizes publication.
    ///
    /// # Errors
    /// Unknown kind, missing record or unavailable storage.
    async fn approved(&self, ticket: &Ticket, question: &Question) -> Result<bool, OneError>;

    /// Consume once and commit before handing authority to another plugin.
    /// On an indeterminate outcome, do not apply the effect.
    ///
    /// # Errors
    /// Invalid question or failure to commit the decision.
    async fn claim(&self, ticket: &Ticket, question: &Question) -> Result<Consumption, OneError>;

    /// Open or reuse a request. Changed inputs replace the pending review.
    ///
    /// # Errors
    /// Unknown kind, invalid inputs or storage unavailable.
    async fn ask(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        question: &Question,
    ) -> Result<Ticket, OneError>;

    /// Present a changed question from the same requester on the same release.
    ///
    /// # Errors
    /// The request is stale, unmodified or does not permit changes.
    async fn revise(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ticket: &Ticket,
        question: &Question,
    ) -> Result<Ticket, OneError>;

    /// Compare both digests, the version and the subject while holding the row lock.
    ///
    /// # Errors
    /// Invalid question, provider or storage failure. Never proceed on an error.
    async fn consume(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ticket: &Ticket,
        question: &Question,
    ) -> Result<Consumption, OneError>;
}

/// Only the approvals plugin may install the decision service.
#[derive(Clone, Debug, Default)]
pub struct ApprovalRecords {
    inner: BoundSlot<dyn Approvals>,
}

ever_one_core::single_provider_slot!(ApprovalRecords, inner, dyn Approvals);

impl ApprovalRecords {
    /// Install the decision service.
    ///
    /// # Errors
    /// The caller does not own this slot.
    pub fn install(&self, provider: Arc<dyn Approvals>) -> Result<(), OneError> {
        self.inner.install(provider)
    }

    /// The installed service.
    ///
    /// # Errors
    /// No service has been configured.
    pub fn get(&self) -> Result<Arc<dyn Approvals>, OneError> {
        self.inner
            .get()
            .ok_or_else(|| OneError::NotConfigured("approval service unavailable".into()))
    }
}

/// The server grants the owner of each kind its own keys.
#[derive(Clone)]
pub struct ApprovalKinds {
    inner: KeyedSlot<&'static str, dyn ApprovalKind>,
}

impl Default for ApprovalKinds {
    fn default() -> Self {
        Self {
            inner: KeyedSlot::new(KeyedNames {
                slot: "approval kinds",
                what: "approval kind",
                key: "kind",
            }),
        }
    }
}

impl std::fmt::Debug for ApprovalKinds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalKinds").finish_non_exhaustive()
    }
}

impl ApprovalKinds {
    /// Restrict this registry view to the supplied plugin and its own kinds.
    ///
    /// # Errors
    /// A bound copy cannot grant itself new authority.
    pub fn bound(
        &self,
        plugin: &'static str,
        kinds: &'static [&'static str],
    ) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_as_provider(plugin, kinds)?,
        })
    }

    /// Add a kind under its name.
    ///
    /// # Errors
    /// A different plugin owns the kind.
    pub fn register(&self, kind: Arc<dyn ApprovalKind>) -> Result<(), OneError> {
        self.inner.register(kind, ApprovalKind::id)
    }

    /// Validate a question with its registered kind.
    ///
    /// # Errors
    /// Missing provider, invalid question or incomplete review rule.
    pub fn review(&self, q: &Question) -> Result<Rule, OneError> {
        q.hash()?;
        let kind = self
            .inner
            .get(&q.kind)
            .ok_or_else(|| OneError::NotConfigured("unknown approval kind".into()))?;
        let rule = kind.review(&q.payload)?;
        if rule.permission.is_empty()
            || rule.title.is_empty()
            || rule.title.len() > 256
            || rule.title.chars().any(char::is_control)
        {
            return Err(OneError::invalid("invalid approval rule"));
        }
        Ok(rule)
    }
}
