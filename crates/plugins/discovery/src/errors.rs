//! Refusals: one reason code per way a discovery action says no, the workspace error it travels
//! as through the action layer (`/v1/actions`, MCP, the assistant), and the problem document the
//! REST surface answers with (spec 080 §5, decision 29).
//!
//! The action layer speaks [`OneError`], whose variants are coarse; the reason rides at the head
//! of the message (`source_offline: …`), the way other plugins carry theirs, and the REST surface
//! reads it back to answer with the precise status (413, 422, 429, 501, 503) and a `retryable`
//! member.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ever_one_core::OneError;
use ever_one_discovery_api::SourceError;
use ever_one_http_api::ApiError;
use serde_json::{Map, Value, json};

/// Why a discovery action refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    /// The place reported more items than an inventory may carry (413).
    InventoryTooLarge,
    /// The place's answer broke the inventory's bounds or shapes (422).
    InventoryInvalid,
    /// An on-demand scan of this place ran less than the rate window ago (429).
    ScanRateLimited,
    /// A scan of this place runs now (409).
    ScanRunning,
    /// The place cannot be reached now; asking again later may work (503).
    SourceOffline,
    /// The place cannot do this (an agent too old to scan), or does not carry out this verb now,
    /// said before it is sent (501).
    SourceUnsupported,
    /// The place refused (409).
    SourceRefused,
    /// The place answered something that is not an inventory (422).
    SourceInvalid,
    /// The source's provider failed at its own work (500).
    SourceFailed,
    /// Some chosen items cannot be adopted; the detail names each and why (409).
    AdoptionRefused,
    /// The items changed since the plan the request names was made (409).
    PlanChanged,
    /// The project, or the environment, the adoption's resources were made in was deleted while
    /// they were made; nothing was adopted (409). Not a changed plan: planning again would not
    /// help, choosing where the resources go would.
    ProjectGone,
    /// Another adoption of the same place is under way, or its scan is being recorded; asking
    /// again when it is done may work (409).
    AdoptionUnderWay,
    /// The team, or the server, has as many adoptions under way as it may have at once; asking
    /// again when one is done may work (409).
    TooManyAdoptions,
    /// The adoption was already released (409).
    AlreadyReleased,
    /// The verb is not among those the adoption answers to (422).
    VerbUnavailable,
    /// The place will not act on this adopted object (it dropped it from its alias map, or an
    /// older place refused the map whole), so the verb was not asked for (422).
    AliasesRefused,
    /// A verb that changes what runs was sent and the place did not confirm it in time: it may
    /// have run, so it is not offered as a retry (504).
    ActUnconfirmed,
    /// The input is malformed (400).
    InvalidInput,
}

impl Reason {
    const ALL: [Self; 19] = [
        Self::InventoryTooLarge,
        Self::InventoryInvalid,
        Self::ScanRateLimited,
        Self::ScanRunning,
        Self::SourceOffline,
        Self::SourceUnsupported,
        Self::SourceRefused,
        Self::SourceInvalid,
        Self::SourceFailed,
        Self::AdoptionRefused,
        Self::PlanChanged,
        Self::ProjectGone,
        Self::AdoptionUnderWay,
        Self::TooManyAdoptions,
        Self::AlreadyReleased,
        Self::VerbUnavailable,
        Self::AliasesRefused,
        Self::ActUnconfirmed,
        Self::InvalidInput,
    ];

    /// The code on the wire (the problem document's `reason`).
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InventoryTooLarge => "inventory_too_large",
            Self::InventoryInvalid => "inventory_invalid",
            Self::ScanRateLimited => "scan_rate_limited",
            Self::ScanRunning => "scan_running",
            Self::SourceOffline => "source_offline",
            Self::SourceUnsupported => "source_unsupported",
            Self::SourceRefused => "source_refused",
            Self::SourceInvalid => "source_invalid",
            Self::SourceFailed => "source_failed",
            Self::AdoptionRefused => "adoption_refused",
            Self::PlanChanged => "plan_changed",
            Self::ProjectGone => "project_gone",
            Self::AdoptionUnderWay => "adoption_under_way",
            Self::TooManyAdoptions => "too_many_adoptions",
            Self::AlreadyReleased => "already_released",
            Self::VerbUnavailable => "verb_unavailable",
            Self::AliasesRefused => "aliases_refused",
            Self::ActUnconfirmed => "act_unconfirmed",
            Self::InvalidInput => "invalid_input",
        }
    }

    /// The HTTP status the REST surface answers with.
    const fn status(self) -> u16 {
        match self {
            Self::InventoryTooLarge => 413,
            Self::InventoryInvalid
            | Self::SourceInvalid
            | Self::VerbUnavailable
            | Self::AliasesRefused => 422,
            Self::ScanRateLimited => 429,
            Self::ScanRunning
            | Self::SourceRefused
            | Self::AdoptionRefused
            | Self::PlanChanged
            | Self::ProjectGone
            | Self::AdoptionUnderWay
            | Self::TooManyAdoptions
            | Self::AlreadyReleased => 409,
            Self::SourceOffline => 503,
            Self::SourceUnsupported => 501,
            Self::ActUnconfirmed => 504,
            Self::SourceFailed => 500,
            Self::InvalidInput => 400,
        }
    }

    /// Whether asking again later, unchanged, may succeed.
    const fn retryable(self) -> bool {
        matches!(
            self,
            Self::SourceOffline
                | Self::ScanRateLimited
                | Self::ScanRunning
                | Self::AdoptionUnderWay
                | Self::TooManyAdoptions
        )
    }

    const fn title(self) -> &'static str {
        match self {
            Self::InventoryTooLarge => "Inventory too large",
            Self::InventoryInvalid | Self::SourceInvalid => "Not a valid inventory",
            Self::ScanRateLimited => "Too many scans",
            Self::ScanRunning => "A scan is running",
            Self::SourceOffline => "Source offline",
            Self::SourceUnsupported => "Not supported by this source",
            Self::SourceRefused => "Refused by the source",
            Self::SourceFailed => "Internal error",
            Self::AdoptionRefused => "Cannot adopt",
            Self::PlanChanged => "The plan changed",
            Self::ProjectGone => "The project or environment is gone",
            Self::AdoptionUnderWay => "An adoption is under way",
            Self::TooManyAdoptions => "Too many adoptions at once",
            Self::AlreadyReleased => "Already released",
            Self::VerbUnavailable => "Not available for this adoption",
            Self::AliasesRefused => "The place refused its adopted objects",
            Self::ActUnconfirmed => "Not confirmed",
            Self::InvalidInput => "Invalid request",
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
        Reason::ScanRateLimited => OneError::TooMany(message),
        Reason::ScanRunning
        | Reason::SourceOffline
        | Reason::SourceRefused
        | Reason::AdoptionRefused
        | Reason::PlanChanged
        | Reason::ProjectGone
        | Reason::AdoptionUnderWay
        | Reason::TooManyAdoptions
        | Reason::AlreadyReleased
        | Reason::ActUnconfirmed => OneError::Conflict(message),
        Reason::SourceUnsupported => OneError::NotConfigured(message),
        Reason::SourceFailed => OneError::Internal(message),
        Reason::InventoryTooLarge
        | Reason::InventoryInvalid
        | Reason::SourceInvalid
        | Reason::VerbUnavailable
        | Reason::AliasesRefused
        | Reason::InvalidInput => OneError::Invalid(message),
    }
}

/// The reason a refusal made by [`refuse`] carries; `None` for any other error.
pub(crate) fn reason_of(e: &OneError) -> Option<Reason> {
    match e {
        OneError::Invalid(d)
        | OneError::Conflict(d)
        | OneError::TooMany(d)
        | OneError::NotConfigured(d)
        | OneError::Internal(d) => d.split_once(':').and_then(|(head, _)| Reason::parse(head)),
        _ => None,
    }
}

/// Malformed input.
pub(crate) fn invalid(detail: &str) -> OneError {
    refuse(Reason::InvalidInput, detail)
}

/// The reason and the sentence for a source's refusal. The sentence is the source's own, cut
/// short; a source never puts a value from the place in it.
pub(crate) fn source_reason(e: &SourceError) -> (Reason, String) {
    let reason = match e {
        SourceError::NotFound => Reason::InvalidInput,
        SourceError::Offline(_) => Reason::SourceOffline,
        SourceError::Unsupported(_) => Reason::SourceUnsupported,
        SourceError::Refused(_) => Reason::SourceRefused,
        SourceError::Invalid(_) => Reason::SourceInvalid,
        SourceError::Internal(_) => Reason::SourceFailed,
        SourceError::Unconfirmed(_) => Reason::ActUnconfirmed,
    };
    if let SourceError::Internal(cause) = e {
        // A provider's own failure can quote its storage: the log has it, the scan row (which
        // every reader of the workspace sees) a fixed sentence.
        tracing::warn!(%cause, "discovery: a source failed at its own work");
        return (reason, "the source failed at its own work".to_owned());
    }
    if let SourceError::Unconfirmed(cause) = e {
        tracing::info!(%cause, "discovery: a change was sent and not confirmed in time");
        return (
            reason,
            "the server did not confirm in time; check its status before trying again".to_owned(),
        );
    }
    (reason, e.to_string().chars().take(500).collect())
}

/// A source's refusal as the workspace error (no such place is a plain 404).
pub(crate) fn from_source(e: &SourceError) -> OneError {
    if *e == SourceError::NotFound {
        return OneError::not_found("source");
    }
    let (reason, detail) = source_reason(e);
    refuse(reason, &detail)
}

/// A problem document (RFC 9457) with the discovery members `reason` and `retryable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    kind: String,
    status: u16,
    title: String,
    detail: String,
    reason: Option<&'static str>,
    retryable: bool,
}

impl Problem {
    /// The status, for tests.
    #[cfg(test)]
    pub(crate) const fn status(&self) -> u16 {
        self.status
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
        }
    }
}

impl From<OneError> for Problem {
    fn from(e: OneError) -> Self {
        let known = match &e {
            OneError::Invalid(d)
            | OneError::Conflict(d)
            | OneError::TooMany(d)
            | OneError::NotConfigured(d)
            | OneError::Internal(d) => d
                .split_once(':')
                .and_then(|(head, _)| Reason::parse(head))
                .map(|r| (r, d.clone())),
            _ => None,
        };
        match known {
            // An internal failure keeps its cause in the log, never in the answer.
            Some((Reason::SourceFailed, detail)) => {
                tracing::error!(%detail, "discovery: a source failed");
                Self::from(ApiError::internal())
            }
            Some((reason, detail)) => Self {
                kind: reason.as_str().replace('_', "-"),
                status: reason.status(),
                title: reason.title().to_owned(),
                detail,
                reason: Some(reason.as_str()),
                retryable: reason.retryable(),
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
    use ever_one_core::OneError;
    use ever_one_discovery_api::SourceError;

    use super::{Problem, Reason, from_source, refuse};

    #[test]
    fn every_reason_reads_back_from_its_error_with_its_status() {
        for reason in Reason::ALL {
            let problem = Problem::from(refuse(reason, "why"));
            if reason == Reason::SourceFailed {
                assert_eq!(problem.status(), 500);
                assert_eq!(problem.reason, None, "an internal cause stays in the log");
                assert!(!problem.detail.contains("why"));
                continue;
            }
            assert_eq!(problem.reason, Some(reason.as_str()), "{reason:?}");
            assert_eq!(problem.status(), reason.status(), "{reason:?}");
        }
        // Control: an error without a reason keeps the generic mapping.
        let plain = Problem::from(OneError::not_found("item `x`"));
        assert_eq!((plain.status(), plain.reason), (404, None));
        // A message that merely starts with a word and a colon is not a reason.
        let other = Problem::from(OneError::invalid("source_id: too long"));
        assert_eq!((other.status(), other.reason), (400, None));
    }

    #[test]
    fn source_errors_map_to_the_spec_statuses() {
        let status = |e: SourceError| Problem::from(from_source(&e)).status();
        assert_eq!(status(SourceError::NotFound), 404);
        assert_eq!(status(SourceError::Offline("agent".into())), 503);
        assert_eq!(status(SourceError::Unsupported("old".into())), 501);
        assert_eq!(status(SourceError::Invalid("bad".into())), 422);
        assert_eq!(status(SourceError::Refused("no".into())), 409);
        let offline = Problem::from(from_source(&SourceError::Offline("agent".into())));
        assert!(offline.retryable);
        assert!(!Problem::from(from_source(&SourceError::Invalid("x".into()))).retryable);
        assert!(refuse(Reason::SourceOffline, "x").is_retryable());
        // A change sent and not confirmed: 504, and never offered as a retry.
        let unconfirmed = Problem::from(from_source(&SourceError::Unconfirmed(
            "no answer from node srv_1 in time".into(),
        )));
        assert_eq!(unconfirmed.status(), 504);
        assert!(!unconfirmed.retryable);
        assert_eq!(unconfirmed.reason, Some("act_unconfirmed"));
        assert!(
            unconfirmed
                .detail
                .contains("check its status before trying again")
        );
        // A provider's own failure is never stored as it said it.
        let (_, stored) = super::source_reason(&SourceError::Internal(
            "relation p_compute.targets: secret".into(),
        ));
        assert!(
            !stored.contains("p_compute") && !stored.contains("secret"),
            "{stored}"
        );
        let (_, offline) = super::source_reason(&SourceError::Offline("agent down".into()));
        assert!(
            offline.contains("agent down"),
            "control: a refusal keeps its words"
        );
    }
}
