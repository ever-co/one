//! Serving the built `SolidJS` app.
//!
//! Hashed assets under `/assets/` are immutable for a year; everything else that is not an API,
//! real-time or health route falls back to `index.html` (no-cache), so client-side routes like
//! `/projects/…` load the app. If the build directory is missing, the API still serves.

use axum::Router;
use axum::http::{HeaderValue, header};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

/// Adds the static app and the client-route fallback.
pub(crate) fn mount(router: Router) -> Router {
    let dir = std::env::var("ONE_WEB_DIR").unwrap_or_else(|_| "apps/app/dist".to_owned());
    let index = std::path::Path::new(&dir).join("index.html");
    if !index.exists() {
        tracing::warn!(%dir, "no built web app found; serving the API only");
        return router;
    }
    let assets = Router::new()
        .nest_service(
            "/assets",
            ServeDir::new(std::path::Path::new(&dir).join("assets")),
        )
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        ));
    let shell = ServeDir::new(&dir).fallback(ServeFile::new(index));
    router.merge(assets).fallback_service(
        tower::ServiceBuilder::new()
            .layer(SetResponseHeaderLayer::if_not_present(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache"),
            ))
            .service(shell),
    )
}
