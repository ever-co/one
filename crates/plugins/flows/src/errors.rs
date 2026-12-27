//! Refusals: one reason code per way a flows action says no, the workspace error it travels as
//! through the action layer (`/v1/actions`, MCP, the assistant), and the problem document the REST
//! surface answers with.
//!
//! The reason rides at the head of the error's message (`document_invalid: …`), the way other
//! plugins carry theirs. A document's validation problems travel as JSON after the reason, so an
//! agent reading the action's error sees every problem, and the REST surface answers 422 with a
//! `problems` member.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ever_one_core::OneError;
use ever_one_flow_api::Problem as DocProblem;
use ever_one_http_api::ApiError;
use serde_json::{Map, Value, json};

/// Why a flows action refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    /// The input is malformed (400).
    InvalidInput,
    /// The document has problems; the detail lists them (422).
    DocumentInvalid,
    /// The workflow was deleted (409).
    Deleted,
    /// A hook's secret was revealed already; rotate it for a new one (409).
    SecretRevealed,
}

impl Reason {
    const ALL: [Self; 4] = [
        Self::InvalidInput,
        Self::DocumentInvalid,
        Self::Deleted,
        Self::SecretRevealed,
    ];

    /// The code on the wire (the problem document's `reason`).
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::DocumentInvalid => "document_invalid",
            Self::Deleted => "workflow_deleted",
            Self::SecretRevealed => "secret_revealed",
        }
    }

    const fn status(self) -> u16 {
        match self {
            Self::InvalidInput => 400,
            Self::DocumentInvalid => 422,
            Self::Deleted | Self::SecretRevealed => 409,
        }
    }

    const fn kind(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid-input",
            Self::DocumentInvalid => "document-invalid",
            Self::Deleted => "workflow-deleted",
            Self::SecretRevealed => "secret-revealed",
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::InvalidInput => "Invalid request",
            Self::DocumentInvalid => "The workflow has problems",
            Self::Deleted => "The workflow was deleted",
            Self::SecretRevealed => "The secret was shown already",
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
        Reason::InvalidInput | Reason::DocumentInvalid => OneError::Invalid(message),
        Reason::Deleted | Reason::SecretRevealed => OneError::Conflict(message),
    }
}

/// Malformed input.
pub(crate) fn invalid(detail: &str) -> OneError {
    refuse(Reason::InvalidInput, detail)
}

/// A document's problems, as the refusal of a save.
pub(crate) fn document(problems: &[DocProblem]) -> OneError {
    let listed = serde_json::to_string(problems).unwrap_or_else(|_| "[]".to_owned());
    refuse(Reason::DocumentInvalid, &listed)
}

/// A problem document (RFC 9457) with the flows members `reason` and, for an invalid document,
/// `problems`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Problem {
    kind: &'static str,
    status: u16,
    title: &'static str,
    detail: String,
    reason: Option<&'static str>,
    problems: Option<Box<Value>>,
}

impl From<ApiError> for Problem {
    fn from(e: ApiError) -> Self {
        Self {
            kind: e.kind,
            status: e.status,
            title: e.title,
            detail: e.detail,
            reason: e.reason,
            problems: None,
        }
    }
}

impl From<OneError> for Problem {
    fn from(e: OneError) -> Self {
        let known = match &e {
            OneError::Invalid(d) | OneError::Conflict(d) => d
                .split_once(": ")
                .and_then(|(head, rest)| Reason::parse(head).map(|r| (r, rest.to_owned()))),
            _ => None,
        };
        match known {
            Some((Reason::DocumentInvalid, listed)) => {
                let problems: Value = serde_json::from_str(&listed).unwrap_or(Value::Null);
                let count = problems.as_array().map_or(0, Vec::len);
                Self {
                    kind: Reason::DocumentInvalid.kind(),
                    status: Reason::DocumentInvalid.status(),
                    title: Reason::DocumentInvalid.title(),
                    detail: format!(
                        "the workflow has {count} problem{}",
                        if count == 1 { "" } else { "s" }
                    ),
                    reason: Some(Reason::DocumentInvalid.as_str()),
                    problems: Some(Box::new(problems)),
                }
            }
            Some((reason, detail)) => Self {
                kind: reason.kind(),
                status: reason.status(),
                title: reason.title(),
                detail,
                reason: Some(reason.as_str()),
                problems: None,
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
        }
        if let Some(problems) = self.problems {
            body.insert("problems".into(), *problems);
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
    use super::{Problem, document, invalid};
    use ever_one_core::OneError;
    use ever_one_flow_api::Problem as DocProblem;

    #[test]
    fn a_documents_problems_travel_through_the_error_and_come_back_as_a_list() {
        let problems = vec![DocProblem::new("cycle", "/edges/2", "a → b closes a loop")];
        let error = document(&problems);
        assert!(error.to_string().contains("document_invalid"));
        assert!(
            error.to_string().contains("/edges/2"),
            "an agent reads the problem"
        );
        let answer = Problem::from(error);
        assert_eq!(answer.status, 422);
        assert_eq!(answer.problems.unwrap()[0]["code"], "cycle");
        // Control: a plain refusal carries no list.
        let plain = Problem::from(invalid("bad"));
        assert_eq!(plain.status, 400);
        assert!(plain.problems.is_none());
        assert_eq!(Problem::from(OneError::not_found("x")).status, 404);
    }
}
