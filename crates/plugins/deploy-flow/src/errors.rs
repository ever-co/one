//! Refusals: one reason code per way a deploy-flow action says no. The action layer speaks
//! [`OneError`]; the reason rides at the head of its message (`detect_rate_limited: …`), and the
//! REST surface reads it back into a problem document with `reason` and `retryable` members.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ever_one_core::OneError;
use ever_one_http_api::ApiError;
use serde_json::{Map, Value, json};

/// Why a deploy-flow action refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    /// The input is malformed (400).
    InvalidInput,
    /// More detections than the workspace's limit this minute (429).
    DetectRateLimited,
    /// More searches than the workspace's limit this minute (429).
    SearchRateLimited,
    /// The Git host cannot do this (search, or show files) (501).
    HostUnsupported,
    /// The Git host failed or limited anonymous reads; asking again later may work (503).
    HostUnavailable,
    /// The flow is past the step this action needs (409).
    FlowState,
    /// The plan changed since it was confirmed (409; the body carries the new plan).
    PlanChanged,
    /// A pre-flight blocker stops the create; nothing was made (422; the body carries the
    /// findings).
    PlanBlocked,
    /// An idempotency key was used for another request (409).
    IdempotencyMismatch,
}

impl Reason {
    const ALL: [Self; 9] = [
        Self::InvalidInput,
        Self::DetectRateLimited,
        Self::SearchRateLimited,
        Self::HostUnsupported,
        Self::HostUnavailable,
        Self::FlowState,
        Self::PlanChanged,
        Self::PlanBlocked,
        Self::IdempotencyMismatch,
    ];

    /// The code on the wire.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::DetectRateLimited => "detect_rate_limited",
            Self::SearchRateLimited => "search_rate_limited",
            Self::HostUnsupported => "host_unsupported",
            Self::HostUnavailable => "host_unavailable",
            Self::FlowState => "flow_state",
            Self::PlanChanged => "plan_changed",
            Self::PlanBlocked => "plan_blocked",
            Self::IdempotencyMismatch => "idempotency_mismatch",
        }
    }

    const fn status(self) -> u16 {
        match self {
            Self::InvalidInput => 400,
            Self::DetectRateLimited | Self::SearchRateLimited => 429,
            Self::HostUnsupported => 501,
            Self::HostUnavailable => 503,
            Self::FlowState | Self::PlanChanged | Self::IdempotencyMismatch => 409,
            Self::PlanBlocked => 422,
        }
    }

    const fn retryable(self) -> bool {
        matches!(
            self,
            Self::DetectRateLimited | Self::SearchRateLimited | Self::HostUnavailable
        )
    }

    const fn title(self) -> &'static str {
        match self {
            Self::InvalidInput => "Invalid request",
            Self::DetectRateLimited => "Too many detections",
            Self::SearchRateLimited => "Too many searches",
            Self::HostUnsupported => "Not supported by this Git host",
            Self::HostUnavailable => "Git host unavailable",
            Self::FlowState => "Not at this step",
            Self::PlanChanged => "The plan changed",
            Self::PlanBlocked => "Blocked by the pre-flight checks",
            Self::IdempotencyMismatch => "Idempotency key reused",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.as_str() == text)
    }
}

/// The workspace error a refusal travels as.
pub(crate) fn refuse(reason: Reason, detail: &str) -> OneError {
    let message = format!("{}: {detail}", reason.as_str());
    match reason {
        Reason::InvalidInput | Reason::PlanBlocked => OneError::Invalid(message),
        Reason::DetectRateLimited | Reason::SearchRateLimited => OneError::TooMany(message),
        Reason::HostUnsupported => OneError::NotConfigured(message),
        Reason::HostUnavailable
        | Reason::FlowState
        | Reason::PlanChanged
        | Reason::IdempotencyMismatch => OneError::Conflict(message),
    }
}

/// Malformed input.
pub(crate) fn invalid(detail: &str) -> OneError {
    refuse(Reason::InvalidInput, detail)
}

/// A host's failure as a refusal: an unsupported verb, a limit, or a host that did not answer.
/// Other errors (not found, forbidden, invalid) pass as they are.
pub(crate) fn from_host(e: OneError) -> OneError {
    match e {
        OneError::NotConfigured(why) if !why.starts_with("host_unsupported:") => {
            refuse(Reason::HostUnsupported, &why)
        }
        OneError::TooMany(why) => refuse(Reason::HostUnavailable, &why),
        OneError::Upstream { service, .. } => refuse(
            Reason::HostUnavailable,
            &format!("{service} did not answer"),
        ),
        other => other,
    }
}

/// A problem document (RFC 9457) with the members `reason` and `retryable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    kind: String,
    status: u16,
    title: String,
    detail: String,
    reason: Option<&'static str>,
    retryable: bool,
    /// More members (a create's new plan).
    extra: Map<String, Value>,
}

impl Problem {
    /// The problem with one more member.
    pub(crate) fn with(mut self, key: &str, value: Value) -> Self {
        self.extra.insert(key.to_owned(), value);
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
            | OneError::NotConfigured(d) => d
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
        for (key, value) in self.extra {
            body.entry(key).or_insert(value);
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

    use super::{Problem, Reason, from_host, refuse};

    #[test]
    fn every_reason_reads_back_with_its_status() {
        for reason in Reason::ALL {
            let problem = Problem::from(refuse(reason, "why"));
            assert_eq!(problem.reason, Some(reason.as_str()), "{reason:?}");
            assert_eq!(problem.status, reason.status(), "{reason:?}");
        }
        // Control: an error without a reason keeps the generic mapping.
        let plain = Problem::from(OneError::not_found("flow `x`"));
        assert_eq!((plain.status, plain.reason), (404, None));
        let other = Problem::from(OneError::invalid("repository: too long"));
        assert_eq!((other.status, other.reason), (400, None));
    }

    #[test]
    fn host_failures_become_refusals() {
        let unsupported = Problem::from(from_host(OneError::NotConfigured(
            "git does not support `search_public`".into(),
        )));
        assert_eq!(unsupported.status, 501);
        let limited = Problem::from(from_host(OneError::TooMany("anonymous limit".into())));
        assert_eq!((limited.status, limited.retryable), (503, true));
        // A not-found passes as it is.
        assert_eq!(
            Problem::from(from_host(OneError::not_found("x"))).status,
            404
        );
    }
}
