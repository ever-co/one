//! A stand-in for the Kubernetes API server, for tests: it records every request it receives and
//! answers `200 {}` unless told otherwise.
//!
//! It holds no objects. A test that needs a particular answer (a 404 for one path, a refusal of
//! every delete) installs a responder with [`FakeApiServer::answer_with`]; everything the responder
//! declines gets the default answer.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::IntoResponse as _;
use serde_json::Value;

/// One request the stand-in received.
#[derive(Debug, Clone)]
pub struct Recorded {
    /// The method.
    pub method: Method,
    /// The path, without the query.
    pub path: String,
    /// The query, as sent.
    pub query: Option<String>,
    /// The `Content-Type` header.
    pub content_type: Option<String>,
    /// The `Authorization` header.
    pub authorization: Option<String>,
    /// The `Accept` header.
    pub accept: Option<String>,
    /// The body, byte for byte.
    pub body: Vec<u8>,
}

impl Recorded {
    /// The body as JSON; `Null` when it is not JSON.
    #[must_use]
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

type Responder = dyn Fn(&Recorded) -> Option<(StatusCode, Value)> + Send + Sync;

/// The stand-in. Clones share one record.
#[derive(Clone, Default)]
pub struct FakeApiServer {
    calls: Arc<Mutex<Vec<Recorded>>>,
    fail_deletes: Arc<AtomicBool>,
    responder: Arc<Mutex<Option<Arc<Responder>>>>,
    held: Arc<Mutex<BTreeSet<String>>>,
}

impl std::fmt::Debug for FakeApiServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeApiServer").finish_non_exhaustive()
    }
}

impl FakeApiServer {
    /// A stand-in that accepts everything.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Serves it on a loopback port; returns its base URL. The server stops with the runtime
    /// that started it.
    ///
    /// # Panics
    /// When no loopback port can be bound (a test environment without networking).
    #[allow(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "a test helper: no loopback port means the test cannot run"
    )]
    pub async fn serve(&self) -> String {
        let fake = self.clone();
        let router = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let fake = fake.clone();
                async move { fake.reply(method, &uri, &headers, &body).await }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let port = listener.local_addr().expect("the bound address").port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    /// Serves it over TLS on a loopback port, with a certificate for `127.0.0.1` and `localhost`
    /// signed by a CA made for this server; returns its base URL and that CA (PEM), which is what
    /// a kubeconfig's `certificate-authority-data` carries. The server stops with the runtime
    /// that started it.
    ///
    /// # Panics
    /// When no loopback port can be bound or the certificate cannot be made (a test environment
    /// without networking or randomness).
    #[allow(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "a test helper: without a port or a certificate the test cannot run"
    )]
    pub async fn serve_tls(&self) -> (String, String) {
        use rustls::pki_types::pem::PemObject as _;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};

        let mut ca = rcgen::CertificateParams::default();
        ca.distinguished_name.push(
            rcgen::DnType::CommonName,
            "ever-one fake API server CA (tests only)",
        );
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let ca_key = rcgen::KeyPair::generate().expect("a CA key");
        let issuer = rcgen::CertifiedIssuer::self_signed(ca, ca_key).expect("the CA");
        let mut leaf =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("the server's names");
        leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_key = rcgen::KeyPair::generate().expect("a server key");
        let cert = leaf
            .signed_by(&leaf_key, &issuer)
            .expect("the server certificate");
        let certs: Vec<CertificateDer<'static>> = vec![cert.der().clone()];
        let key = PrivateKeyDer::from_pem_slice(leaf_key.serialize_pem().as_bytes())
            .expect("the server key");
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("the server configuration");
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let port = listener.local_addr().expect("the bound address").port();
        let fake = self.clone();
        let router = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let fake = fake.clone();
                async move { fake.reply(method, &uri, &headers, &body).await }
            },
        );
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let (acceptor, router) = (acceptor.clone(), router.clone());
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let service = hyper::service::service_fn(
                        move |request: hyper::Request<hyper::body::Incoming>| {
                            let mut router = router.clone();
                            async move {
                                let response = tower::Service::call(
                                    &mut router,
                                    request.map(axum::body::Body::new),
                                )
                                .await;
                                Ok::<_, std::convert::Infallible>(
                                    response.unwrap_or_else(|never| match never {}),
                                )
                            }
                        },
                    );
                    let _ = hyper_util::server::conn::auto::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                    .await;
                });
            }
        });
        (format!("https://127.0.0.1:{port}"), issuer.pem())
    }

    /// [`FakeApiServer::handle`], unless the path is held: then the reply never comes.
    async fn reply(
        &self,
        method: Method,
        uri: &Uri,
        headers: &HeaderMap,
        body: &Bytes,
    ) -> axum::response::Response {
        let reply = self.handle(method, uri, headers, body);
        let held = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(uri.path());
        if held {
            std::future::pending::<()>().await;
        }
        reply
    }

    fn handle(
        &self,
        method: Method,
        uri: &Uri,
        headers: &HeaderMap,
        body: &Bytes,
    ) -> axum::response::Response {
        let text = |name: header::HeaderName| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let call = Recorded {
            method,
            path: uri.path().to_owned(),
            query: uri.query().map(str::to_owned),
            content_type: text(header::CONTENT_TYPE),
            authorization: text(header::AUTHORIZATION),
            accept: text(header::ACCEPT),
            body: body.to_vec(),
        };
        let responder = self
            .responder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let scripted = responder.and_then(|respond| respond(&call));
        let (status, answer) = scripted.unwrap_or_else(|| {
            if call.method == Method::DELETE && self.fail_deletes.load(Ordering::SeqCst) {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Value::Object(serde_json::Map::new()),
                )
            } else {
                (StatusCode::OK, Value::Object(serde_json::Map::new()))
            }
        });
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        // A string answer is plain text, as a pod's log is.
        if let Value::String(text) = answer {
            return (status, [(header::CONTENT_TYPE, "text/plain")], text).into_response();
        }
        (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            answer.to_string(),
        )
            .into_response()
    }

    /// The requests received since the last `take`.
    #[must_use]
    pub fn take(&self) -> Vec<Recorded> {
        std::mem::take(&mut *self.calls.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Refuses every delete with `503` from now on (an unreachable cluster), or accepts them
    /// again.
    pub fn fail_deletes(&self, fail: bool) {
        self.fail_deletes.store(fail, Ordering::SeqCst);
    }

    /// Never replies to a request for `path` from now on (it is recorded, and its connection stays
    /// open), for a test of a caller that stops waiting. A responder that sleeps instead keeps a
    /// thread of the test's runtime, and the runtime's timers may be waiting for that thread: the
    /// caller's time limit then fires only once the sleep is over, in a race with the reply.
    pub fn hold(&self, path: impl Into<String>) {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.into());
    }

    /// Answers with `respond` from now on; a request it answers `None` for gets the default. A
    /// string answer goes out as plain text (a pod's log), anything else as JSON.
    pub fn answer_with(
        &self,
        respond: impl Fn(&Recorded) -> Option<(StatusCode, Value)> + Send + Sync + 'static,
    ) {
        *self
            .responder
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(respond));
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use super::FakeApiServer;

    #[tokio::test]
    async fn it_records_what_it_receives_and_can_refuse_deletes() {
        let fake = FakeApiServer::new();
        let base = fake.serve().await;
        let http = reqwest::Client::new();
        let ok = http
            .post(format!("{base}/api/v1/namespaces/n/secrets?x=1"))
            .json(&json!({ "a": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.text().await.unwrap(), "{}");

        fake.fail_deletes(true);
        let refused = http.delete(format!("{base}/x")).send().await.unwrap();
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        // The control: with the switch off again, the same delete is accepted.
        fake.fail_deletes(false);
        let accepted = http.delete(format!("{base}/x")).send().await.unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);

        let calls = fake.take();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].method, Method::POST);
        assert_eq!(calls[0].path, "/api/v1/namespaces/n/secrets");
        assert_eq!(calls[0].query.as_deref(), Some("x=1"));
        assert_eq!(calls[0].json(), json!({ "a": 1 }));
        assert!(fake.take().is_empty(), "take empties the record");
    }

    #[tokio::test]
    async fn it_never_replies_to_a_path_it_holds() {
        let fake = FakeApiServer::new();
        let base = fake.serve().await;
        fake.hold("/held");
        let http = reqwest::Client::new();
        let held = http.get(format!("{base}/held?x=1")).send();
        let waited = tokio::time::timeout(std::time::Duration::from_millis(300), held).await;
        assert!(waited.is_err(), "{waited:?}");
        // The control: another path is answered, and both were recorded.
        let free = http.get(format!("{base}/free")).send().await.unwrap();
        assert_eq!(free.status(), StatusCode::OK);
        let paths: Vec<String> = fake.take().into_iter().map(|c| c.path).collect();
        assert_eq!(paths, ["/held", "/free"]);
    }
}
