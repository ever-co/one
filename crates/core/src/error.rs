//! The workspace error type.
//!
//! One error enum crosses crate boundaries so that a plugin, the host and a binary all speak the
//! same failure vocabulary. Variants are coarse on purpose: they map to how a caller must *react*
//! (retry, reject, escalate), not to where the failure happened — the `tracing` span carries that.

use core::fmt;

/// The result type used throughout the workspace.
pub type Result<T, E = OneError> = core::result::Result<T, E>;

/// Anything that can go wrong inside Ever One.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OneError {
    /// The caller asked for something that does not exist.
    #[error("not found: {0}")]
    NotFound(String),

    /// The request is malformed or violates an invariant the caller could have checked.
    #[error("invalid: {0}")]
    Invalid(String),

    /// The caller is not permitted to do this — including a plugin exceeding its declared
    /// capabilities, which is a programming error rather than a user error.
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// A money-specific failure: currency mismatch, overflow, precision loss, unbalanced entry.
    /// Separate from [`OneError::Invalid`] because the money path is monitored separately and
    /// these must never be swallowed by a generic handler.
    #[error("money: {0}")]
    Money(String),

    /// Two writers raced and this one must retry.
    #[error("conflict: {0}")]
    Conflict(String),

    /// The caller is asking too often, and may act on this by waiting.
    ///
    /// Distinct from [`OneError::Invalid`], which means the caller could have checked first, and
    /// from [`OneError::Forbidden`], which no amount of waiting changes. It carries a
    /// human-readable retry hint rather than a duration because the surfaces that raise it measure
    /// different windows and a single unit would be a lie in most of them.
    #[error("too many: {0}")]
    TooMany(String),

    /// A dependency outside the process failed (database, gateway, provider).
    #[error("upstream {service}: {message}")]
    Upstream {
        /// Which dependency failed.
        service: String,
        /// What it said.
        message: String,
    },

    /// A provider this installation does not have configured (no credentials, plugin off) —
    /// an honest "not here", not a failure.
    #[error("not configured: {0}")]
    NotConfigured(String),

    /// The workspace requires a sign-in method this request's session (or key) has not
    /// satisfied (spec 011). Carries the method (`sso:<config>` or a login provider id), so the
    /// app can offer to satisfy it.
    #[error("sign-in method required: {0}")]
    SsoRequired(String),

    /// The workspace requires a second factor (spec 044 decision 26a) and the person acting has
    /// none: they reach only the enrolment of one. Service accounts are exempt.
    #[error("second factor required")]
    SecondFactorRequired,

    /// A failure the caller cannot act on.
    #[error("internal: {0}")]
    Internal(String),
}

impl OneError {
    /// Constructs a [`OneError::NotFound`].
    pub fn not_found(what: impl fmt::Display) -> Self {
        Self::NotFound(what.to_string())
    }

    /// Constructs a [`OneError::Invalid`].
    pub fn invalid(what: impl fmt::Display) -> Self {
        Self::Invalid(what.to_string())
    }

    /// Constructs a [`OneError::Forbidden`].
    pub fn forbidden(what: impl fmt::Display) -> Self {
        Self::Forbidden(what.to_string())
    }

    /// Constructs a [`OneError::TooMany`].
    pub fn too_many(what: impl fmt::Display) -> Self {
        Self::TooMany(what.to_string())
    }

    /// Constructs a [`OneError::Money`].
    pub fn money(what: impl fmt::Display) -> Self {
        Self::Money(what.to_string())
    }

    /// Constructs a [`OneError::Conflict`].
    pub fn conflict(what: impl fmt::Display) -> Self {
        Self::Conflict(what.to_string())
    }

    /// Constructs a [`OneError::Internal`].
    pub fn internal(what: impl fmt::Display) -> Self {
        Self::Internal(what.to_string())
    }

    /// Whether retrying the same operation could plausibly succeed.
    ///
    /// Used by the job runner and by the outbox dispatcher to decide between retry and
    /// dead-letter. A money error is deliberately **not** retryable: retrying an unbalanced
    /// entry produces a second unbalanced entry.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Conflict(_) | Self::Upstream { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::OneError;

    #[test]
    fn only_conflicts_and_upstream_failures_are_retryable() {
        assert!(OneError::conflict("row locked").is_retryable());
        assert!(
            OneError::Upstream {
                service: "stripe".into(),
                message: "503".into()
            }
            .is_retryable()
        );
        assert!(!OneError::money("unbalanced entry").is_retryable());
        assert!(!OneError::invalid("bad handle").is_retryable());
        assert!(!OneError::forbidden("missing capability").is_retryable());
    }

    #[test]
    fn messages_name_the_failure_kind() {
        assert_eq!(
            OneError::not_found("project acme").to_string(),
            "not found: project acme"
        );
        assert_eq!(
            OneError::money("currency mismatch").to_string(),
            "money: currency mismatch"
        );
    }
}
