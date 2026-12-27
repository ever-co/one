//! `ProvisionError`, the one error type of the backend seam (PS §3.4), and its row in the HTTP table.

use std::time::Duration;

/// What a backend operation can fail with (provisioning spec §3.4, plus `NotImplemented`, spec 014
/// decision 9).
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum ProvisionError {
    /// The machine, volume, snapshot or target does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// An action is in progress or the resource is locked.
    #[error("conflict/locked: {0}")]
    Conflict(String),
    /// The backend's own quota (a project's server limit) or the target's limits.
    #[error("quota exceeded: {resource}")]
    QuotaExceeded {
        /// What ran out.
        resource: String,
    },
    /// No capacity for the size in the location.
    #[error("capacity unavailable in {location} for {size}")]
    CapacityUnavailable {
        /// Where.
        location: String,
        /// Which size class.
        size: String,
    },
    /// The backend asked to slow down.
    #[error("rate limited, retry after {retry_after:?}")]
    RateLimited {
        /// How long to wait.
        retry_after: Duration,
    },
    /// The backend answered 5xx or could not be reached.
    #[error("provider unavailable: {0}")]
    ProviderUnavailable(String),
    /// The backend did not finish within the method's timeout.
    #[error("timeout waiting for {0}")]
    Timeout(String),
    /// The pinned or channel image is missing for the target's format.
    #[error("image not found: {0}")]
    ImageNotFound(String),
    /// The request is malformed for this backend.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// Ever One's credential to the target was refused (pages security on-call).
    #[error("unauthorized/forbidden")]
    Unauthorized,
    /// The backend can never do this (e.g. an in-place restore on Hetzner).
    #[error("unsupported on this provider: {0}")]
    Unsupported(String),
    /// The backend of this installation does not implement the operation **yet** (spec 014 decision
    /// 9): the scaffold's answer for a backend that is not built.
    #[error("not implemented by this backend yet: {0}")]
    NotImplemented(String),
    /// Delete protection or a policy rule (export-before-destroy, two approvals).
    #[error("protected resource: {0}")]
    Protected(String),
    /// The same idempotency key with a different request (a caller bug; never retried).
    #[error("idempotency mismatch for {0}")]
    IdempotencyMismatch(String),
    /// Anything else.
    #[error("internal: {0}")]
    Internal(String),
}

impl ProvisionError {
    /// Whether a step may retry the same call (PS §3.4: exactly these four).
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Conflict(_)
                | Self::RateLimited { .. }
                | Self::ProviderUnavailable(_)
                | Self::Timeout(_)
        )
    }

    /// The row of the PS §3.4 HTTP table this error answers with.
    #[must_use]
    pub const fn http(&self) -> HttpRow {
        let (status, code, retryable, scope) = match self {
            Self::NotFound(_) => (404, "not_found", false, None),
            Self::Conflict(_) => (409, "conflict", true, None),
            Self::IdempotencyMismatch(_) => (409, "idempotency_mismatch", false, None),
            Self::InvalidRequest(_) => (422, "invalid_request", false, None),
            Self::ImageNotFound(_) => (422, "image_not_found", false, None),
            Self::Protected(_) => (423, "protected", false, None),
            Self::QuotaExceeded { .. } => (429, "quota_exceeded", false, Some("target")),
            Self::RateLimited { .. } => (429, "rate_limited", true, None),
            Self::Internal(_) => (500, "internal", true, None),
            Self::Unsupported(_) => (501, "unsupported", false, None),
            Self::NotImplemented(_) => (501, "not_implemented", false, None),
            Self::Unauthorized => (502, "target_unauthorized", false, None),
            Self::CapacityUnavailable { .. } => (503, "capacity_unavailable", true, None),
            Self::ProviderUnavailable(_) => (503, "provider_unavailable", true, None),
            Self::Timeout(_) => (504, "timeout", true, None),
        };
        HttpRow {
            status,
            code,
            retryable,
            scope,
        }
    }
}

/// The `reason`s a `423 protected` answer carries (PS §3.4).
pub const PROTECTED_REASONS: [&str; 5] = [
    "export_not_verified",
    "second_approval_required",
    "legal_hold",
    "delete_protection",
    "machines_on_target",
];

impl ProvisionError {
    /// `Protected` with one of [`PROTECTED_REASONS`] as its `reason` (`<reason>: <detail>`).
    #[must_use]
    pub fn protected(reason: &str, detail: &str) -> Self {
        Self::Protected(format!("{reason}: {detail}"))
    }

    /// The PS §3.4 `reason` of a `Protected` error, when its message starts with one.
    #[must_use]
    pub fn protected_reason(&self) -> Option<&'static str> {
        let Self::Protected(message) = self else {
            return None;
        };
        let head = message.split(':').next().unwrap_or_default().trim();
        PROTECTED_REASONS.iter().copied().find(|r| *r == head)
    }

    /// The error as the platform API answers it (the PS §3.4 row, with the target when known).
    #[must_use]
    pub fn problem(&self, backend: &str, target_id: &str) -> ever_one_platform_api::Problem {
        use ever_one_platform_api::{Code, Problem};
        let row = self.http();
        let code = Code::parse(row.code).unwrap_or(Code::Internal);
        let detail = match self {
            // Never forward a backend's internal text.
            Self::Internal(_) => "internal error".to_owned(),
            other => other.to_string(),
        };
        let mut problem = Problem::new(code, detail);
        if let Some(scope) = row.scope {
            problem = problem.scope(scope);
        }
        if let Some(reason) = self.protected_reason() {
            problem = problem.reason(reason);
        }
        if matches!(
            self,
            Self::NotImplemented(_)
                | Self::Unsupported(_)
                | Self::QuotaExceeded { .. }
                | Self::Unauthorized
        ) {
            problem = problem.on_target(backend, target_id);
        }
        problem
    }
}

/// One row of the PS §3.4 table: how an error is answered over HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpRow {
    /// The HTTP status.
    pub status: u16,
    /// The problem's `code`.
    pub code: &'static str,
    /// The problem's `retryable`.
    pub retryable: bool,
    /// The problem's `scope` (only `quota_exceeded` has one here: `target`).
    pub scope: Option<&'static str>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::ProvisionError;

    fn every() -> Vec<ProvisionError> {
        vec![
            ProvisionError::NotFound("m".into()),
            ProvisionError::Conflict("m".into()),
            ProvisionError::QuotaExceeded {
                resource: "servers".into(),
            },
            ProvisionError::CapacityUnavailable {
                location: "fsn1".into(),
                size: "Standard".into(),
            },
            ProvisionError::RateLimited {
                retry_after: Duration::from_secs(3),
            },
            ProvisionError::ProviderUnavailable("503".into()),
            ProvisionError::Timeout("create".into()),
            ProvisionError::ImageNotFound("2026.10".into()),
            ProvisionError::InvalidRequest("size".into()),
            ProvisionError::Unauthorized,
            ProvisionError::Unsupported("restore in place".into()),
            ProvisionError::NotImplemented("create".into()),
            ProvisionError::Protected("export_not_verified".into()),
            ProvisionError::IdempotencyMismatch("k".into()),
            ProvisionError::Internal("bug".into()),
        ]
    }

    /// PS §3.4: `retryable()` is exactly `Conflict`, `RateLimited`, `ProviderUnavailable` and `Timeout`.
    #[test]
    fn retryable_errors_are_exactly_the_spec_set() {
        let retryable: Vec<&'static str> = every()
            .iter()
            .filter(|e| e.retryable())
            .map(|e| e.http().code)
            .collect();
        assert_eq!(
            retryable,
            vec![
                "conflict",
                "rate_limited",
                "provider_unavailable",
                "timeout"
            ]
        );
    }

    /// The PS §3.4 table, row by row, plus spec 014's `not_implemented`.
    #[test]
    fn errors_map_to_the_one_http_table() {
        let table: Vec<(u16, &str)> = every()
            .iter()
            .map(|e| (e.http().status, e.http().code))
            .collect();
        assert_eq!(
            table,
            vec![
                (404, "not_found"),
                (409, "conflict"),
                (429, "quota_exceeded"),
                (503, "capacity_unavailable"),
                (429, "rate_limited"),
                (503, "provider_unavailable"),
                (504, "timeout"),
                (422, "image_not_found"),
                (422, "invalid_request"),
                (502, "target_unauthorized"),
                (501, "unsupported"),
                (501, "not_implemented"),
                (423, "protected"),
                (409, "idempotency_mismatch"),
                (500, "internal"),
            ]
        );
        // A backend's own quota is the `target` scope; the tenant and global scopes are the API's.
        assert_eq!(
            ProvisionError::QuotaExceeded {
                resource: "servers".into()
            }
            .http()
            .scope,
            Some("target")
        );
        let protected = ProvisionError::protected("second_approval_required", "one ref");
        assert_eq!(
            protected.protected_reason(),
            Some("second_approval_required")
        );
        assert_eq!(
            protected.problem("hetzner", "hetzner-eu").reason.as_deref(),
            Some("second_approval_required")
        );
        assert_eq!(
            ProvisionError::Protected("free text".into()).protected_reason(),
            None
        );
        // Internal is retryable over HTTP (PS §3.4) although a step does not retry it.
        assert!(ProvisionError::Internal("x".into()).http().retryable);
        assert!(!ProvisionError::Internal("x".into()).retryable());
    }
}
