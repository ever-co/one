//! Embedded, read-only files. No directory access and no second listener behind the gateway.
use std::sync::Arc;

use bytes::Bytes;
use ever_one_app_gateway_core::{Fields, Forward, Upstream};
use http_body_util::{BodyExt as _, Full};
use hyper::http::{Response, StatusCode};

use super::{Out, app};
use crate::shell::Shell;

pub(super) const CSP: &str = "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; object-src 'none'; form-action 'self'; worker-src 'none'; img-src 'self' data:; style-src 'self' 'unsafe-inline'";

/// An asset selected from a previously checked snapshot.
pub struct LocalAsset {
    /// Data of the file.
    pub bytes: Bytes,
    /// Media type of the selected file.
    pub media_type: &'static str,
    /// The file is the app's custom error page.
    pub not_found: bool,
}

/// Lookup of a path already checked by the gateway.
pub type AssetLookup = Arc<dyn Fn(&str) -> Option<LocalAsset> + Send + Sync>;

/// The only app a loopback listener may reach. A lookup never touches the file system.
pub struct LocalSite {
    /// Exact app id in the local policy.
    pub app: String,
    /// The port named in the policy for this embedded app.
    pub port: u16,
    /// Select a file using the gateway-normalized path.
    pub lookup: AssetLookup,
}

impl LocalSite {
    pub(super) fn respond(&self, shell: &Shell, forward: &Forward) -> Response<Out> {
        let method = forward.open.method.as_str();
        let asset = if forward.open.app == self.app
            && matches!(forward.to, Upstream::Port(port) if port == self.port)
            && matches!(method, "GET" | "HEAD")
        {
            (self.lookup)(&forward.path)
        } else {
            None
        };
        let status = if asset.as_ref().is_some_and(|a| !a.not_found) {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        let mime = asset.as_ref().map_or("text/plain", |a| a.media_type);
        let fields: Fields = vec![
            ("content-type".into(), mime.into()),
            ("cache-control".into(), "no-store".into()),
            ("referrer-policy".into(), "no-referrer".into()),
            ("cross-origin-resource-policy".into(), "same-origin".into()),
            ("content-security-policy".into(), CSP.into()),
        ];
        let bytes = asset
            .filter(|_| method == "GET")
            .map_or_else(Bytes::new, |a| a.bytes);
        let mut response = Response::new(Full::new(bytes).map_err(Into::into).boxed_unsync());
        *response.status_mut() = status;
        for (name, value) in shell.answer(&forward.rules, &fields) {
            if let Some((name, value)) = app::field(&name, &value) {
                response.headers_mut().append(name, value);
            }
        }
        response
    }
}
