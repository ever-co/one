//! A separate origin on the local worker's reserved port. No sessions and no
//! control endpoint in installed Apps. Only the operator's terminal has the
//! per-run fragment. The browser never sends it in the request URI.
use super::{Head, Out, ServeError};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ever_one_app_gateway_core::{PreviewAction, PreviewControl};
use http_body_util::{BodyExt as _, Full};
use hyper::{Response, StatusCode, body::Bytes};
use ring::{
    digest::{SHA256, digest},
    rand::{SecureRandom as _, SystemRandom},
};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

const STYLE: &str = include_str!("switcher/ui.css");
const SCRIPT: &str = include_str!("switcher/ui.js");

/// Scoped link between the terminal's local worker and its own gateway.
pub struct LocalSwitcher {
    control: PreviewControl,
    sender: mpsc::Sender<SelectionRequest>,
}

enum Capture {
    Mail,
    Events,
}

/// A read or a request to choose one of the local test people.
pub struct SelectionRequest {
    capture: Option<Capture>,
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

    /// Only the separate authenticated outbox request can receive test messages.
    #[must_use]
    pub fn outbox(&self) -> bool {
        self.capture.is_some()
    }

    /// The operator requested events rather than messages.
    #[must_use]
    pub fn events(&self) -> bool {
        matches!(self.capture, Some(Capture::Events))
    }

    /// Respond on the private operator channel, never on a worker request.
    pub fn answer_outbox(self, messages: &serde_json::Value) {
        if self.outbox() {
            let _ = self.tx.send(messages.to_string().into_bytes());
        }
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
        let (control, url) = PreviewControl::new(port, &bytes);
        let (sender, receiver) = mpsc::channel(4);
        Ok((Self { control, sender }, url, receiver))
    }

    pub(super) async fn handle(
        &self,
        shell: &crate::shell::Shell,
        h: &Head,
    ) -> Option<Response<Out>> {
        let (name, capture) = match shell.preview_action(&self.control, h)? {
            PreviewAction::Refuse => {
                return Some(answer(
                    StatusCode::FORBIDDEN,
                    b"Local preview only".to_vec(),
                    false,
                ));
            }
            PreviewAction::Page => {
                let html = include_str!("switcher/index.html")
                    .replace("/*style*/", STYLE)
                    .replace("/*script*/", SCRIPT);
                return Some(answer(StatusCode::OK, html.into_bytes(), true));
            }
            PreviewAction::Select(name) => (name, None),
            PreviewAction::Outbox => (None, Some(Capture::Mail)),
            PreviewAction::Events => (None, Some(Capture::Events)),
        };
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .try_send(SelectionRequest { capture, name, tx })
            .is_ok()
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
