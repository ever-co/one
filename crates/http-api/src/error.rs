//! RFC 9457 problem details, the one error body every route returns.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ever_one_core::OneError;
use serde::Serialize;

/// The result type for handlers.
pub type ApiResult<T> = Result<T, ApiError>;

/// An error as the HTTP layer reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiError {
    /// A stable, machine-readable kind, e.g. `not-found`. Rendered as `type: "urn:ever-one:{kind}"`.
    #[serde(skip)]
    pub kind: &'static str,
    /// The HTTP status.
    #[serde(skip)]
    pub status: u16,
    /// A short, human-readable summary of the kind.
    pub title: &'static str,
    /// Specific to this occurrence. Never carries secrets or another tenant's data.
    pub detail: String,
    /// An extension member (RFC 9457 §3.2) naming the failure in a client's own vocabulary, e.g.
    /// the framework's `AuthErrorReason` (`token-unavailable`). Rendered only when set.
    #[serde(skip)]
    pub reason: Option<&'static str>,
}

impl ApiError {
    fn new(kind: &'static str, status: StatusCode, title: &'static str, detail: String) -> Self {
        Self {
            kind,
            status: status.as_u16(),
            title,
            detail,
            reason: None,
        }
    }

    /// The same error, carrying `reason` as an extension member.
    #[must_use]
    pub const fn with_reason(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }

    /// 400.
    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(
            "invalid",
            StatusCode::BAD_REQUEST,
            "Invalid request",
            detail.into(),
        )
    }

    /// A credential that is recognised but refused, with its own problem type and status (spec 044
    /// / H23: a paused key is 401 `key_paused`; a key used from outside its networks is 403
    /// `address_not_allowed`).
    #[must_use]
    pub fn credential_refused(
        status: StatusCode,
        kind: &'static str,
        title: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(kind, status, title, detail.into())
    }

    /// 401: no principal, or the credential is not valid.
    #[must_use]
    pub fn unauthenticated() -> Self {
        Self::new(
            "unauthenticated",
            StatusCode::UNAUTHORIZED,
            "Sign in required",
            "This action needs a signed-in account or an API key.".into(),
        )
    }

    /// 403.
    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::new(
            "forbidden",
            StatusCode::FORBIDDEN,
            "Forbidden",
            detail.into(),
        )
    }

    /// 404. Also used for "exists, but in another workspace", so existence never leaks.
    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(
            "not-found",
            StatusCode::NOT_FOUND,
            "Not found",
            detail.into(),
        )
    }

    /// 409.
    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::new("conflict", StatusCode::CONFLICT, "Conflict", detail.into())
    }

    /// 412: an `If-Match` or `If-None-Match` does not hold (the resource changed since the client
    /// read it, or exists when it was to be created).
    pub fn precondition_failed(detail: impl Into<String>) -> Self {
        Self::new(
            "precondition-failed",
            StatusCode::PRECONDITION_FAILED,
            "Precondition failed",
            detail.into(),
        )
    }

    /// 428: a write that replaces something must name the version it read (`If-Match`).
    pub fn precondition_required(detail: impl Into<String>) -> Self {
        Self::new(
            "precondition-required",
            StatusCode::PRECONDITION_REQUIRED,
            "Precondition required",
            detail.into(),
        )
    }

    /// 429.
    pub fn too_many(detail: impl Into<String>) -> Self {
        Self::new(
            "too-many-requests",
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests",
            detail.into(),
        )
    }

    /// 403: the workspace requires a sign-in method this session or key has not satisfied
    /// (spec 011). The detail names the method; the app's gate reads `/v1/sso-oidc/required`.
    pub fn sso_required(method: impl Into<String>) -> Self {
        Self::new(
            "sso-required",
            StatusCode::FORBIDDEN,
            "Single sign-on required",
            method.into(),
        )
    }

    /// 403: the workspace requires a second factor and the person acting has none (spec 044
    /// decision 26a). The app's gate shows the enrolment of one.
    #[must_use]
    pub fn second_factor_required() -> Self {
        Self::new(
            "second-factor-required",
            StatusCode::FORBIDDEN,
            "Second factor required",
            concat!(
                "this team requires a second factor: add a passkey or an authenticator app to ",
                "your account (POST /v1/account/factors/passkey or /v1/account/factors/totp)",
            )
            .to_owned(),
        )
    }

    /// 503: a provider plugin is not configured.
    pub fn not_configured(detail: impl Into<String>) -> Self {
        Self::new(
            "not-configured",
            StatusCode::SERVICE_UNAVAILABLE,
            "Not configured",
            detail.into(),
        )
    }

    /// 502: a dependency outside the process failed.
    pub fn upstream(detail: impl Into<String>) -> Self {
        Self::new(
            "upstream",
            StatusCode::BAD_GATEWAY,
            "Upstream failure",
            detail.into(),
        )
    }

    /// 500. The detail is deliberately generic; the cause goes to the log, not the client.
    #[must_use]
    pub fn internal() -> Self {
        Self::new(
            "internal",
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal error",
            "Something went wrong on our side.".into(),
        )
    }

    /// The status as an [`axum::http::StatusCode`].
    #[must_use]
    pub fn status_code(&self) -> StatusCode {
        StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl From<OneError> for ApiError {
    fn from(error: OneError) -> Self {
        match error {
            OneError::NotFound(detail) => Self::not_found(detail),
            OneError::Invalid(detail) | OneError::Money(detail) => Self::invalid(detail),
            OneError::Forbidden(detail) => Self::forbidden(detail),
            OneError::Conflict(detail) => Self::conflict(detail),
            OneError::TooMany(detail) => Self::too_many(detail),
            OneError::NotConfigured(detail) => Self::not_configured(detail),
            OneError::SsoRequired(method) => Self::sso_required(method),
            OneError::SecondFactorRequired => Self::second_factor_required(),
            OneError::Upstream { service, message } => {
                tracing::warn!(%service, %message, "upstream failure");
                Self::upstream(format!("{service} is unavailable"))
            }
            other => {
                tracing::error!(error = %other, "internal error");
                Self::internal()
            }
        }
    }
}

#[derive(Serialize)]
struct Body<'a> {
    #[serde(rename = "type")]
    kind: String,
    title: &'a str,
    status: u16,
    detail: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Body {
            kind: format!("urn:ever-one:{}", self.kind),
            title: self.title,
            status: self.status,
            detail: &self.detail,
            reason: self.reason,
        };
        let mut response = (self.status_code(), Json(body)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use ever_one_core::OneError;

    use super::ApiError;

    #[test]
    fn core_errors_map_to_their_status() {
        assert_eq!(
            ApiError::from(OneError::not_found("x")).status_code(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ApiError::from(OneError::forbidden("x")).status_code(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            ApiError::from(OneError::conflict("x")).status_code(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            ApiError::from(OneError::internal("db exploded")).status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            ApiError::precondition_failed("x").status_code(),
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(
            ApiError::precondition_required("x").status_code(),
            StatusCode::PRECONDITION_REQUIRED
        );
    }

    #[test]
    fn an_internal_error_never_leaks_its_cause() {
        let error = ApiError::from(OneError::internal("password=hunter2"));
        assert!(!error.detail.contains("hunter2"));
    }

    #[tokio::test]
    async fn problem_json_carries_the_framework_reason() {
        use http_body_util::BodyExt as _;

        let response = ApiError::conflict("Connect GitHub.")
            .with_reason("token-unavailable")
            .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["type"], "urn:ever-one:conflict");
        assert_eq!(body["reason"], "token-unavailable");
        assert_eq!(body["detail"], "Connect GitHub.");
        // Without one, the member is absent rather than null.
        let bytes = ApiError::conflict("x")
            .into_response()
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("reason").is_none(), "{body}");
    }

    #[test]
    fn the_body_is_problem_json() {
        let response = ApiError::not_found("project").into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json"
        );
    }
}
