//! Security headers on every response (NFR-005).

use axum::http::{HeaderName, HeaderValue};
use tower_http::set_header::SetResponseHeaderLayer;

/// The content security policy. Same-origin everything: the SPA calls `/v1` on its own origin and
/// streams `/rt` from it, so no third-party origin is needed by default. Inline styles are allowed
/// for the theme's pre-paint script output only via the style attribute Kobalte sets.
pub(crate) const CSP: &str = "default-src 'self'; \
script-src 'self'; \
style-src 'self' 'unsafe-inline'; \
img-src 'self' data: https:; \
font-src 'self' data:; \
connect-src 'self'; \
frame-ancestors 'none'; \
base-uri 'self'; \
form-action 'self'; \
object-src 'none'";

/// The layers that set the security headers, outermost first.
pub(crate) fn layers() -> Vec<SetResponseHeaderLayer<HeaderValue>> {
    let pairs: [(&'static str, &'static str); 7] = [
        ("content-security-policy", CSP),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "strict-origin-when-cross-origin"),
        ("x-frame-options", "DENY"),
        (
            "strict-transport-security",
            "max-age=31536000; includeSubDomains",
        ),
        (
            "permissions-policy",
            "camera=(), microphone=(self), geolocation=(), payment=()",
        ),
        ("cross-origin-opener-policy", "same-origin"),
    ];
    pairs
        .into_iter()
        .map(|(name, value)| {
            SetResponseHeaderLayer::if_not_present(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            )
        })
        .collect()
}
