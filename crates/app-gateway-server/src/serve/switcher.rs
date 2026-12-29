//! A separate origin on the local worker's reserved port. No sessions and no
//! control endpoint in installed Apps. Only the operator's terminal has the
//! per-run fragment. The browser never sends it in the request URI.
use super::{Head, Out, Peer, ServeError};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use http_body_util::{BodyExt as _, Full};
use hyper::{Response, StatusCode, body::Bytes, http::HeaderMap};
use ring::{
    digest::{Digest, SHA256, digest},
    rand::{SecureRandom as _, SystemRandom},
};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

const PATH: &str = "/.ever/local";
const STYLE: &str = include_str!("switcher/ui.css");
const SCRIPT: &str = include_str!("switcher/ui.js");

/// Scoped link between the terminal's local worker and its own gateway.
pub struct LocalSwitcher {
    host: String,
    pin: Digest,
    sender: mpsc::Sender<SelectionRequest>,
}

/// A read or a request to choose one of the local test people.
pub struct SelectionRequest {
    name: Option<String>,
    tx: oneshot::Sender<Vec<u8>>,
}

impl SelectionRequest {
    /// A disconnected browser must not make a late change.
    #[must_use]
    pub fn canceled(&self) -> bool {
        self.tx.is_closed()
    }

    /// None means the operator only needs a fresh view.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Reply with labels from the current signed preview policy only.
    pub fn answer(self, app: &str, people: &[&str], current: &str) {
        let data = serde_json::json!({"app":app,"people":people,"current":current});
        let _ = self.tx.send(data.to_string().into_bytes());
    }
}

impl LocalSwitcher {
    /// Issue one local link. Share it only with the developer running this preview.
    ///
    /// # Errors
    /// The listener has no assigned port or the random source is unavailable.
    pub fn open(port: u16) -> Result<(Self, String, mpsc::Receiver<SelectionRequest>), ServeError> {
        if port == 0 {
            return Err(ServeError::Unsafe("missing local port".into()));
        }
        let mut bytes = [0u8; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| ServeError::Unsafe("no local random source".into()))?;
        let key = URL_SAFE_NO_PAD.encode(bytes);
        let pin = digest(&SHA256, key.as_bytes());
        let host = format!("apps.localhost:{port}");
        let url = format!("http://{host}{PATH}#{key}");
        let (sender, receiver) = mpsc::channel(4);
        Ok((Self { host, pin, sender }, url, receiver))
    }

    pub(super) async fn handle(&self, h: &Head, headers: &HeaderMap) -> Option<Response<Out>> {
        if h.path != PATH || h.host != self.host {
            return None;
        }
        let refused = || {
            Some(answer(
                StatusCode::FORBIDDEN,
                b"Local preview only".to_vec(),
                false,
            ))
        };
        if h.query.is_some()
            || !matches!(&h.peer,Peer::Address(ip) if ip=="127.0.0.1"||ip=="::1")
            || ["authorization", "upgrade", "transfer-encoding", "expect"]
                .iter()
                .any(|key| headers.contains_key(*key))
            || headers.get("content-length").is_some_and(|v| v != "0")
        {
            return refused();
        }
        if h.method == "GET" {
            let html = include_str!("switcher/index.html")
                .replace("/*style*/", STYLE)
                .replace("/*script*/", SCRIPT);
            return Some(answer(StatusCode::OK, html.into_bytes(), true));
        }
        let one = |key: &str| {
            let mut values = headers.get_all(key).iter();
            let text = values.next()?.to_str().ok()?;
            values.next().is_none().then_some(text)
        };
        let origin = format!("http://{}", self.host);
        if h.method != "POST"
            || one("origin") != Some(origin.as_str())
            || one("sec-fetch-site") != Some("same-origin")
            || !one("x-ever-preview").is_some_and(|value| {
                value.len() == 43 && digest(&SHA256, value.as_bytes()).as_ref() == self.pin.as_ref()
            })
        {
            return refused();
        }
        let name = if headers.contains_key("x-ever-person") {
            let Some(name) = one("x-ever-person").filter(|n| {
                (1..=48).contains(&n.len())
                    && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }) else {
                return refused();
            };
            Some(name.to_string())
        } else {
            None
        };
        let (tx, rx) = oneshot::channel();
        if self.sender.try_send(SelectionRequest { name, tx }).is_ok()
            && let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_secs(3), rx).await
        {
            return Some(answer(StatusCode::OK, bytes, false));
        }
        Some(answer(StatusCode::CONFLICT, vec![], false))
    }
}

fn answer(status: StatusCode, bytes: Vec<u8>, html: bool) -> Response<Out> {
    let hash =
        |value: &str| STANDARD.encode(digest(&SHA256, value.replace("\r\n", "\n").as_bytes()));
    let csp = format!(
        "default-src 'none'; script-src 'sha256-{}'; style-src 'sha256-{}'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        hash(SCRIPT),
        hash(STYLE)
    );
    Response::builder()
        .status(status)
        .header(
            "content-type",
            if html {
                "text/html; charset=utf-8"
            } else if status == StatusCode::OK {
                "application/json"
            } else {
                "text/plain"
            },
        )
        .header("content-security-policy", csp)
        .header("cache-control", "no-store")
        .header("cross-origin-resource-policy", "same-origin")
        .header("cross-origin-opener-policy", "same-origin")
        .header("referrer-policy", "same-origin")
        .header("x-content-type-options", "nosniff")
        .header("connection", "close")
        .body(
            Full::new(Bytes::from(bytes))
                .map_err(Into::into)
                .boxed_unsync(),
        )
        .unwrap_or_else(|_| {
            let mut failed = Response::new(Full::default().map_err(Into::into).boxed_unsync());
            *failed.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            failed
        })
}
