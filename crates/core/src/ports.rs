//! The ports the core depends on.
//!
//! Each trait here is implemented by a higher tier (the database, the runtime) and consumed by the
//! tiers that must not depend on it. Expressing a need as a port in the foundation is what keeps
//! the tier rule intact — and lets the consumer be tested with an in-memory fake.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::error::Result;
use crate::event::Topic;

/// The source of "now".
///
/// Injected everywhere a timestamp is taken, so tests are deterministic. Nothing in the workspace
/// calls `SystemTime::now()` directly.
pub trait Clock: Send + Sync {
    /// The current instant, UTC.
    fn now(&self) -> OffsetDateTime;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// An event queued for publication.
///
/// Deliberately *not* an [`crate::event::Event`]: `id` and `seq` are assigned by the outbox when
/// the row is written, so a caller cannot invent them and cannot publish out of band.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEvent {
    /// The fan-out key.
    pub topic: Topic,
    /// What happened, e.g. `project.created`.
    pub event_type: String,
    /// The facts.
    pub data: serde_json::Value,
}

impl PendingEvent {
    /// Builds a pending event.
    #[must_use]
    pub fn new(
        topic: impl Into<Topic>,
        event_type: impl Into<String>,
        data: serde_json::Value,
    ) -> Self {
        Self {
            topic: topic.into(),
            event_type: event_type.into(),
            data,
        }
    }
}

/// A unit of deferred work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    /// The handler's identifier, e.g. `vcs-github.reconcile`.
    pub kind: String,
    /// Handler-defined arguments.
    pub payload: serde_json::Value,
    /// The earliest moment the job may run. `None` means as soon as a worker is free.
    #[serde(with = "time::serde::rfc3339::option")]
    pub run_at: Option<OffsetDateTime>,
}

impl JobSpec {
    /// A job to run as soon as possible.
    #[must_use]
    pub fn now(kind: impl Into<String>, payload: serde_json::Value) -> Self {
        Self {
            kind: kind.into(),
            payload,
            run_at: None,
        }
    }

    /// A job to run no earlier than `at`.
    #[must_use]
    pub fn at(kind: impl Into<String>, payload: serde_json::Value, at: OffsetDateTime) -> Self {
        Self {
            kind: kind.into(),
            payload,
            run_at: Some(at),
        }
    }
}

/// Reads committed events awaiting delivery, and records that they were delivered.
///
/// The dispatcher belongs to the real-time tier but must read the outbox, which the database tier
/// owns; both sit in T2, so neither may depend on the other. This port is the meeting point.
#[async_trait]
pub trait OutboxSource: Send + Sync {
    /// Committed, undelivered events in commit order, oldest first.
    ///
    /// # Errors
    /// Propagates the storage failure.
    async fn undispatched(&self, limit: i64) -> Result<Vec<crate::event::Event>>;

    /// Records that these events were fanned out. Must be idempotent: a dispatcher that crashes
    /// between delivering and marking will deliver again, and the second pass must not look like a
    /// new event to anyone.
    ///
    /// # Errors
    /// Propagates the storage failure.
    async fn mark_dispatched(&self, ids: &[ulid::Ulid]) -> Result<u64>;
}

#[async_trait]
impl<T: OutboxSource + ?Sized> OutboxSource for std::sync::Arc<T> {
    async fn undispatched(&self, limit: i64) -> Result<Vec<crate::event::Event>> {
        (**self).undispatched(limit).await
    }

    async fn mark_dispatched(&self, ids: &[ulid::Ulid]) -> Result<u64> {
        (**self).mark_dispatched(ids).await
    }
}

/// Seals values at rest, and opens them again.
///
/// A contract that must keep something sealed (queued mail carries sign-in links) takes this port
/// rather than the key ring itself, which is a primitive two tiers up: `ever_one_crypto::Sealer`
/// implements it.
pub trait Sealing: Send + Sync {
    /// Seals `plaintext`, bound to `aad`: it opens only with the same `aad`.
    ///
    /// # Errors
    /// [`crate::OneError::Internal`] when it cannot be sealed.
    fn seal_text(&self, plaintext: &str, aad: &str) -> Result<String>;

    /// Opens what [`Sealing::seal_text`] sealed with `aad`.
    ///
    /// # Errors
    /// - [`crate::OneError::NotConfigured`] when it names a key this process does not hold:
    ///   another process may hold it (a rollout, or a key rotation under way).
    /// - [`crate::OneError::Invalid`] for anything else that does not open: not sealed, damaged,
    ///   tampered with, or sealed for another `aad`. No process can open it.
    fn open_text(&self, sealed: &str, aad: &str) -> Result<String>;
}

impl<T: Sealing + ?Sized> Sealing for std::sync::Arc<T> {
    fn seal_text(&self, plaintext: &str, aad: &str) -> Result<String> {
        (**self).seal_text(plaintext, aad)
    }

    fn open_text(&self, sealed: &str, aad: &str) -> Result<String> {
        (**self).open_text(sealed, aad)
    }
}

/// Decides whether a principal holds a permission in a workspace.
///
/// One evaluator for every surface — HTTP, real-time subscriptions, the assistant, MCP — so a
/// capability reachable one way and refused another cannot happen. Implemented by the tenancy
/// tier; until it is wired, [`DenyAll`] refuses everything that needs a workspace permission.
#[async_trait]
pub trait Authorizer: Send + Sync {
    /// `Ok(())` when allowed; [`crate::OneError::Forbidden`] when the principal is a member without
    /// the permission; [`crate::OneError::NotFound`] when the principal is not a member at all (so
    /// a workspace's existence never leaks).
    ///
    /// # Errors
    /// As above, plus storage failures.
    async fn authorize(
        &self,
        principal: &crate::Principal,
        workspace: crate::WorkspaceId,
        permission: &str,
    ) -> Result<()>;

    /// Require the key itself to name every requested permission, in addition to
    /// the role and object checks. An authorizer without key records refuses.
    ///
    /// # Errors
    /// Refuses a missing, inactive or insufficiently scoped key, or a failed lookup.
    async fn authorize_key_scopes(
        &self,
        _principal: &crate::Principal,
        _workspace: crate::WorkspaceId,
        _required: &[&str],
    ) -> Result<()> {
        Err(crate::OneError::forbidden(
            "explicit API key scopes required",
        ))
    }

    /// [`Authorizer::authorize`] for an object at `scope` (spec 044 / H23 decision 9): the
    /// workspace role's grant together with the role bindings whose scope contains the object.
    /// Outside every scope where the principal can read, the answer is
    /// [`crate::OneError::NotFound`]; inside one, a missing permission is
    /// [`crate::OneError::Forbidden`] naming the token and the scope.
    ///
    /// The default asks [`Authorizer::authorize`], so an authorizer without bindings, and every
    /// call site written before scopes, behave as before.
    ///
    /// # Errors
    /// As above, plus storage failures.
    async fn authorize_scoped(
        &self,
        principal: &crate::Principal,
        workspace: crate::WorkspaceId,
        permission: &str,
        scope: &crate::AccessScope,
    ) -> Result<()> {
        let _ = scope;
        self.authorize(principal, workspace, permission).await
    }

    /// Whether `principal` holds `permission` on at least one object of `workspace` (spec 044 /
    /// H23 decision 9): the check a scoped list, or an action on one object, makes before it reads
    /// anything, so nothing is looked up for a principal who can act nowhere. Refusals as
    /// [`Authorizer::authorize_scoped`]: not found unless the principal can read something there.
    ///
    /// The default asks [`Authorizer::authorize`].
    ///
    /// # Errors
    /// As above, plus storage failures.
    async fn authorize_anywhere(
        &self,
        principal: &crate::Principal,
        workspace: crate::WorkspaceId,
        permission: &str,
    ) -> Result<()> {
        self.authorize(principal, workspace, permission).await
    }
}

/// The authorizer used before tenancy exists: refuses every workspace permission.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

#[async_trait]
impl Authorizer for DenyAll {
    async fn authorize(
        &self,
        _principal: &crate::Principal,
        _workspace: crate::WorkspaceId,
        permission: &str,
    ) -> Result<()> {
        Err(crate::OneError::forbidden(format!(
            "no authorizer is configured for `{permission}`"
        )))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::{Clock, JobSpec, SystemClock};

    #[test]
    fn a_scheduled_job_carries_its_time() {
        let at = datetime!(2026-10-20 12:00 UTC);
        let job = JobSpec::at("vcs-github.reconcile", json!({}), at);
        assert_eq!(job.run_at, Some(at));
        assert_eq!(JobSpec::now("x", json!(null)).run_at, None);
    }

    #[test]
    fn the_system_clock_is_utc() {
        assert!(SystemClock.now().offset().is_utc());
    }
}
