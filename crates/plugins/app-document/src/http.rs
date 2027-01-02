//! The published schema (spec 089 / H68 decision 8, T17): `GET /v1/app-document/schema/2.json`
//! answers the JSON Schema of an App document of version 2, for editors (the comment line
//! `ever-one app init` writes points at it). It is the same bytes for everyone: no session, no
//! workspace, nothing read from the request, a fixed type and a cache header. Switched off, it
//! answers `feature_off` as the actions do.

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ever_one_app_document::APP_DOCUMENT_SCHEMA;
use ever_one_http_api::ApiError;

use crate::feature_off;

/// Where the schema of version 2 is served, under the plugin's `/v1/app-document`.
pub(crate) const SCHEMA_ROUTE: &str = "/schema/2.json";

/// The schema's media type.
const SCHEMA_TYPE: &str = "application/schema+json";

/// How long an editor or a proxy may keep it: it changes only with a new build.
const SCHEMA_CACHE: &str = "public, max-age=3600";

/// The plugin's routes; `on` is whether it is switched on.
pub(crate) fn router(on: bool) -> Router {
    if on {
        Router::new().route(SCHEMA_ROUTE, get(schema))
    } else {
        Router::new().route(SCHEMA_ROUTE, get(off))
    }
}

/// The schema's bytes, as the shared crate holds them.
async fn schema() -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(SCHEMA_TYPE)),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static(SCHEMA_CACHE),
            ),
        ],
        APP_DOCUMENT_SCHEMA,
    )
        .into_response()
}

/// Switched off: `feature_off`, as every action answers.
async fn off() -> Response {
    ApiError::from(feature_off()).into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt as _;

    use super::{SCHEMA_CACHE, SCHEMA_ROUTE, SCHEMA_TYPE, router};

    async fn get(on: bool) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let request = Request::get(SCHEMA_ROUTE).body(Body::empty()).unwrap();
        let response = router(on).oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    }

    #[tokio::test]
    async fn the_schema_is_the_shared_bytes_with_a_fixed_type_and_a_cache_header() {
        let (status, headers, body) = get(true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], SCHEMA_TYPE);
        assert_eq!(headers[header::CACHE_CONTROL], SCHEMA_CACHE);
        assert_eq!(body, ever_one_app_document::APP_DOCUMENT_SCHEMA.as_bytes());
        let schema: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(schema["title"], "App document, version 2");
    }

    #[tokio::test]
    async fn switched_off_it_answers_feature_off() {
        let (status, _, body) = get(false).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|d| d.starts_with("feature_off")),
            "{problem}"
        );
    }
}
