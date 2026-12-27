//! The `OpenAPI` document: the root's own routes plus every plugin's fragment.

use ever_one_http_api::HttpSurface;
use utoipa::openapi::{InfoBuilder, OpenApi, OpenApiBuilder, Server};

/// Builds the merged document.
pub(crate) fn document(surfaces: &[Box<dyn HttpSurface>]) -> OpenApi {
    let mut doc = OpenApiBuilder::new()
        .info(
            InfoBuilder::new()
                .title("Ever One API")
                .version(env!("CARGO_PKG_VERSION"))
                .description(Some(
                    "The Ever One platform API. Every action available in the app is available \
                     here (constitution IX). Errors are RFC 9457 problem+json.",
                ))
                .build(),
        )
        .servers(Some(vec![Server::new("/")]))
        .build();
    for surface in surfaces {
        if let Some(fragment) = surface.openapi() {
            doc.merge(fragment);
        }
    }
    // The core routes of the program engine (spec 023), outside the plugin surfaces.
    doc.merge(ever_one_programs::surface::openapi());
    doc
}
