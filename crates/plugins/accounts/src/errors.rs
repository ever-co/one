//! Refusals: one reason code per way an `accounts` action says no, the workspace error it travels
//! as through the action layer (`/v1/actions`, MCP, the assistant), and the problem document the
//! REST surface answers with. The reason rides at the head of the message (`credential_refused:
//! …`), as in the discovery plugin, and the REST surface reads it back for the precise status.
//!
//! No refusal carries a credential value: the details are this plugin's own sentences, or a
//! provider's message cleaned with [`ever_one_account_api::Credential::redact`].

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ever_one_account_api::AccountError;
use ever_one_core::OneError;
use ever_one_http_api::ApiError;
use serde_json::{Map, Value, json};

/// Why an `accounts` action refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    /// The provider refused the credential (422).
    CredentialRefused,
    /// The credential is malformed for the provider (422).
    CredentialInvalid,
    /// The credential reads none of the provider's kinds (422).
    NothingReadable,
    /// The account is connected already in this workspace (409).
    AlreadyConnected,
    /// The connection was disconnected (409).
    Disconnected,
    /// The provider refused the connection's credential: verify it or connect again (409).
    Revoked,
    /// Too many connects in a minute (429).
    ConnectRateLimited,
    /// The provider cannot be reached now, or asked to wait (503).
    ProviderUnavailable,
    /// The secrets backend failed (503).
    BackendFailed,
    /// The input is malformed (400).
    InvalidInput,
    /// The server is adopted already: a live adoption names it (409).
    AlreadyAdopted,
    /// What was named is not a server a connected account holds, or cannot be adopted the way
    /// asked (422).
    NotAdoptable,
    /// The connection's hourly budget (half the provider's rate) is spent: try again once the
    /// hour ends (429).
    BudgetSpent,
    /// `compute` could not say whether an adopted server still exists: try again (503).
    ComputeUnavailable,
    /// No importer reads the item's kind or the file's name (422).
    NoImporter,
    /// What was named is not a project a connected account holds, the importer refused it, or
    /// its values cannot be copied (422).
    NotImportable,
    /// The plan changed since it was confirmed: review the new one (409).
    PlanChanged,
    /// A blocker stands (a variable without a value, the deploy plan's own): nothing applied
    /// (422).
    PlanBlocked,
    /// This installation has no Git deploy flow, which applies an import (503, not worth asking
    /// again).
    DeployFlowUnavailable,
    /// The idempotency key was used for another request (409).
    IdempotencyMismatch,
    /// The import is not `planned`: an import is applied once (409).
    ImportState,
}

impl Reason {
    const ALL: [Self; 21] = [
        Self::CredentialRefused,
        Self::CredentialInvalid,
        Self::NothingReadable,
        Self::AlreadyConnected,
        Self::Disconnected,
        Self::Revoked,
        Self::ConnectRateLimited,
        Self::ProviderUnavailable,
        Self::BackendFailed,
        Self::InvalidInput,
        Self::AlreadyAdopted,
        Self::NotAdoptable,
        Self::BudgetSpent,
        Self::ComputeUnavailable,
        Self::NoImporter,
        Self::NotImportable,
        Self::PlanChanged,
        Self::PlanBlocked,
        Self::DeployFlowUnavailable,
        Self::IdempotencyMismatch,
        Self::ImportState,
    ];

    /// The code on the wire (the problem document's `reason`).
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::CredentialRefused => "credential_refused",
            Self::CredentialInvalid => "credential_invalid",
            Self::NothingReadable => "nothing_readable",
            Self::AlreadyConnected => "already_connected",
            Self::Disconnected => "disconnected",
            Self::Revoked => "revoked",
            Self::ConnectRateLimited => "connect_rate_limited",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::BackendFailed => "backend_failed",
            Self::InvalidInput => "invalid_input",
            Self::AlreadyAdopted => "already_adopted",
            Self::NotAdoptable => "not_adoptable",
            Self::BudgetSpent => "budget_spent",
            Self::ComputeUnavailable => "compute_unavailable",
            Self::NoImporter => "no_importer",
            Self::NotImportable => "not_importable",
            Self::PlanChanged => "plan_changed",
            Self::PlanBlocked => "plan_blocked",
            Self::DeployFlowUnavailable => "deploy_flow_unavailable",
            Self::IdempotencyMismatch => "idempotency_mismatch",
            Self::ImportState => "import_state",
        }
    }

    const fn status(self) -> u16 {
        match self {
            Self::CredentialRefused
            | Self::CredentialInvalid
            | Self::NothingReadable
            | Self::NotAdoptable
            | Self::NoImporter
            | Self::NotImportable
            | Self::PlanBlocked => 422,
            Self::AlreadyConnected
            | Self::Disconnected
            | Self::Revoked
            | Self::AlreadyAdopted
            | Self::PlanChanged
            | Self::IdempotencyMismatch
            | Self::ImportState => 409,
            Self::ConnectRateLimited | Self::BudgetSpent => 429,
            Self::ProviderUnavailable
            | Self::BackendFailed
            | Self::ComputeUnavailable
            | Self::DeployFlowUnavailable => 503,
            Self::InvalidInput => 400,
        }
    }

    const fn retryable(self) -> bool {
        matches!(
            self,
            Self::ConnectRateLimited
                | Self::ProviderUnavailable
                | Self::BackendFailed
                | Self::BudgetSpent
                | Self::ComputeUnavailable
        )
    }

    const fn title(self) -> &'static str {
        match self {
            Self::CredentialRefused => "Credential refused",
            Self::CredentialInvalid => "Credential not valid",
            Self::NothingReadable => "Nothing readable",
            Self::AlreadyConnected => "Already connected",
            Self::Disconnected => "Disconnected",
            Self::Revoked => "Credential revoked",
            Self::ConnectRateLimited => "Too many connects",
            Self::ProviderUnavailable => "Provider unavailable",
            Self::BackendFailed => "Secrets backend unavailable",
            Self::InvalidInput => "Invalid request",
            Self::AlreadyAdopted => "Already adopted",
            Self::NotAdoptable => "Not adoptable",
            Self::BudgetSpent => "Budget spent",
            Self::ComputeUnavailable => "Compute unavailable",
            Self::NoImporter => "No importer",
            Self::NotImportable => "Not importable",
            Self::PlanChanged => "Plan changed",
            Self::PlanBlocked => "Plan blocked",
            Self::DeployFlowUnavailable => "Deploy flow unavailable",
            Self::IdempotencyMismatch => "Idempotency key used",
            Self::ImportState => "Import not planned",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.as_str() == text)
    }
}

/// The workspace error a refusal travels as: the reason at the head of the message.
pub(crate) fn refuse(reason: Reason, detail: &str) -> OneError {
    let message = format!("{}: {detail}", reason.as_str());
    match reason {
        Reason::ConnectRateLimited | Reason::BudgetSpent => OneError::TooMany(message),
        Reason::AlreadyConnected
        | Reason::Disconnected
        | Reason::Revoked
        | Reason::AlreadyAdopted
        | Reason::PlanChanged
        | Reason::IdempotencyMismatch
        | Reason::ImportState => OneError::Conflict(message),
        Reason::ProviderUnavailable
        | Reason::BackendFailed
        | Reason::ComputeUnavailable
        | Reason::DeployFlowUnavailable => OneError::Upstream {
            service: "accounts".into(),
            message,
        },
        Reason::CredentialRefused
        | Reason::CredentialInvalid
        | Reason::NothingReadable
        | Reason::InvalidInput
        | Reason::NotAdoptable
        | Reason::NoImporter
        | Reason::NotImportable
        | Reason::PlanBlocked => OneError::Invalid(message),
    }
}

/// Malformed input.
pub(crate) fn invalid(detail: &str) -> OneError {
    refuse(Reason::InvalidInput, detail)
}

/// A provider's refusal at connect or verify, as the workspace error. `clean` is the provider's
/// message already cleaned of the credential's values.
pub(crate) fn from_provider(error: &AccountError, clean: &str) -> OneError {
    let detail: String = clean.chars().take(300).collect();
    match error {
        AccountError::Unauthorized(_) => refuse(Reason::CredentialRefused, &detail),
        AccountError::Invalid(_) => refuse(Reason::CredentialInvalid, &detail),
        AccountError::Forbidden { .. } | AccountError::Unsupported(_) => {
            refuse(Reason::NothingReadable, &detail)
        }
        AccountError::RateLimited { .. } | AccountError::Transient(_) | AccountError::NotFound => {
            refuse(Reason::ProviderUnavailable, &detail)
        }
    }
}

/// A problem document (RFC 9457) with the members `reason` and `retryable`, and the extension
/// members a refusal carries (an import's new `plan`, its blocking `findings`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    kind: String,
    status: u16,
    title: String,
    detail: String,
    reason: Option<&'static str>,
    retryable: bool,
    extra: Map<String, Value>,
}

impl Problem {
    /// The same problem with the extension member `name` (never one of the standard members).
    pub(crate) fn with(mut self, name: &str, value: Value) -> Self {
        if !matches!(
            name,
            "type" | "title" | "status" | "detail" | "reason" | "retryable"
        ) {
            self.extra.insert(name.to_owned(), value);
        }
        self
    }
}

impl From<ApiError> for Problem {
    fn from(e: ApiError) -> Self {
        Self {
            kind: e.kind.to_owned(),
            status: e.status,
            title: e.title.to_owned(),
            detail: e.detail,
            reason: e.reason,
            retryable: false,
            extra: Map::new(),
        }
    }
}

impl From<OneError> for Problem {
    fn from(e: OneError) -> Self {
        let known = match &e {
            OneError::Invalid(d)
            | OneError::Conflict(d)
            | OneError::TooMany(d)
            | OneError::Upstream { message: d, .. } => d
                .split_once(':')
                .and_then(|(head, _)| Reason::parse(head))
                .map(|r| (r, d.clone())),
            _ => None,
        };
        match known {
            Some((reason, detail)) => Self {
                kind: reason.as_str().replace('_', "-"),
                status: reason.status(),
                title: reason.title().to_owned(),
                detail,
                reason: Some(reason.as_str()),
                retryable: reason.retryable(),
                extra: Map::new(),
            },
            None => Self::from(ApiError::from(e)),
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let mut body = Map::new();
        body.insert("type".into(), json!(format!("urn:ever-one:{}", self.kind)));
        body.insert("title".into(), json!(self.title));
        body.insert("status".into(), json!(self.status));
        body.insert("detail".into(), json!(self.detail));
        if let Some(reason) = self.reason {
            body.insert("reason".into(), json!(reason));
            body.insert("retryable".into(), json!(self.retryable));
        }
        body.extend(self.extra);
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (status, Json(Value::Object(body))).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

#[cfg(test)]
mod tests {
    use ever_one_account_api::AccountError;
    use ever_one_core::OneError;

    use super::{Problem, Reason, from_provider, refuse};

    #[test]
    fn every_reason_reads_back_from_its_error_with_its_status() {
        for reason in Reason::ALL {
            let problem = Problem::from(refuse(reason, "why"));
            assert_eq!(problem.reason, Some(reason.as_str()), "{reason:?}");
            assert_eq!(problem.status, reason.status(), "{reason:?}");
        }
        // Control: an error without a reason keeps the generic mapping.
        let plain = Problem::from(OneError::not_found("connection `x`"));
        assert_eq!((plain.status, plain.reason), (404, None));
    }

    /// An import's refusal carries its new plan or its findings as extension members, which never
    /// take a standard member's place.
    #[test]
    fn a_problem_carries_extension_members_but_never_over_a_standard_one() {
        let problem = Problem::from(refuse(Reason::PlanChanged, "the plan changed"))
            .with("plan", serde_json::json!({ "plan_hash": "n" }))
            .with("reason", serde_json::json!("other"))
            .with("status", serde_json::json!(200));
        assert_eq!(problem.extra.len(), 1, "{:?}", problem.extra);
        assert_eq!(problem.extra["plan"]["plan_hash"], "n");
        assert_eq!(
            (problem.status, problem.reason),
            (409, Some("plan_changed"))
        );
    }

    #[test]
    fn provider_refusals_map_to_reasons() {
        let reason = |e: AccountError| Problem::from(from_provider(&e, "said no")).reason;
        assert_eq!(
            reason(AccountError::Unauthorized("x".into())),
            Some("credential_refused")
        );
        assert_eq!(
            reason(AccountError::Transient("x".into())),
            Some("provider_unavailable")
        );
        assert_eq!(
            reason(AccountError::Invalid("x".into())),
            Some("credential_invalid")
        );
        let long = "y".repeat(1000);
        let problem = Problem::from(from_provider(&AccountError::Transient(long.clone()), &long));
        assert!(
            problem.detail.len() < 400,
            "a provider's message is cut short"
        );
    }
}
