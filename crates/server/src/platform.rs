//! The platform listener (spec 014 decision 6) and `ever-one platform …`.
//!
//! The Provisioner, Inference and runtime-release APIs are internal: they are served on a second
//! listener, `ONE_PLATFORM_BIND`, never on `ONE_BIND`. TLS with rustls; client certificates are
//! verified against the caller CA (`ONE_PLATFORM_CLIENT_CA`), and the caller is the certificate's
//! URI SAN `spiffe://<trust domain>/caller/<caller>/<env>`, for this installation's environment
//! only. A connection without a certificate is accepted and answered `401` on every route (the
//! contract's 401 is observable); a certificate that does not chain to the CA fails the handshake.
//! Routes come from the plugins' `HttpSurface::platform_router()`, mounted only for plugins that
//! declare `Capability::PlatformApi`.
//!
//! The **instance listener** (spec 017 decision 1), `ONE_INFERENCE_BIND`, serves the plugins'
//! `HttpSurface::instance_router()` — the inference gateway's data plane — on the same connection
//! machinery: client certificates are verified against the Instance CA (`ONE_INFERENCE_CLIENT_CA`)
//! and the instance is the URI SAN `spiffe://<trust domain>/instance/<id>`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use ever_one_platform_api::caller::{
    TRUST_DOMAIN, caller_from_sans, caller_spiffe_id, valid_caller_name,
};
use ever_one_platform_api::server::route_not_found;
use ever_one_platform_api::{CallerIdentity, InstanceIdentity, Problem};
use ever_one_plugin_api::Capability;
use rcgen::string::Ia5String;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use tokio_util::sync::CancellationToken;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::trace::TraceLayer;

use crate::composition::Composition;

/// What the listener needs (`ONE_PLATFORM_*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListenerConfig {
    /// `ONE_PLATFORM_BIND`.
    pub(crate) bind: SocketAddr,
    /// `ONE_PLATFORM_TLS_CERT`: the server certificate chain (PEM).
    pub(crate) cert: PathBuf,
    /// `ONE_PLATFORM_TLS_KEY`: its key (PEM).
    pub(crate) key: PathBuf,
    /// `ONE_PLATFORM_CLIENT_CA`: the caller CA (PEM, one or more certificates).
    pub(crate) client_ca: PathBuf,
    /// `ONE_PLATFORM_ENV`: `dev`, `stage` or `prod`; certificates for another env are refused.
    pub(crate) env: String,
    /// `ONE_PLATFORM_TRUST_DOMAIN`: default `one.ever.co`.
    pub(crate) trust_domain: String,
}

impl ListenerConfig {
    /// The listener's configuration, or `None` when `ONE_PLATFORM_BIND` is not set.
    pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    /// As [`ListenerConfig::from_env`], over any lookup (tests).
    pub(crate) fn from_lookup(
        get: &impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let names = [
            "ONE_PLATFORM_TLS_CERT",
            "ONE_PLATFORM_TLS_KEY",
            "ONE_PLATFORM_CLIENT_CA",
            "ONE_PLATFORM_ENV",
        ];
        let Some(bind) = set("ONE_PLATFORM_BIND") else {
            if let Some(stray) = names.iter().find(|n| set(n).is_some()) {
                anyhow::bail!("{stray} is set but ONE_PLATFORM_BIND is not: set both, or neither");
            }
            return Ok(None);
        };
        let need = |name: &str| {
            set(name).with_context(|| {
                format!("ONE_PLATFORM_BIND is set: {name} is required too (spec 014 decision 6)")
            })
        };
        let env = need("ONE_PLATFORM_ENV")?;
        anyhow::ensure!(
            matches!(env.as_str(), "dev" | "stage" | "prod"),
            "ONE_PLATFORM_ENV must be dev, stage or prod, not `{env}`"
        );
        Ok(Some(Self {
            bind: bind
                .parse()
                .context("ONE_PLATFORM_BIND must be an address such as 0.0.0.0:9443")?,
            cert: need("ONE_PLATFORM_TLS_CERT")?.into(),
            key: need("ONE_PLATFORM_TLS_KEY")?.into(),
            client_ca: need("ONE_PLATFORM_CLIENT_CA")?.into(),
            env,
            trust_domain: set("ONE_PLATFORM_TRUST_DOMAIN")
                .unwrap_or_else(|| TRUST_DOMAIN.to_owned()),
        }))
    }

    /// The TLS configuration from the PEM files.
    pub(crate) fn tls(&self) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        let read =
            |path: &Path| std::fs::read(path).with_context(|| format!("read {}", path.display()));
        tls_config(
            &read(&self.cert)?,
            &read(&self.key)?,
            &read(&self.client_ca)?,
        )
    }
}

/// What the instance listener needs (`ONE_INFERENCE_*`, spec 017 decision 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstanceListenerConfig {
    /// `ONE_INFERENCE_BIND`.
    pub(crate) bind: SocketAddr,
    /// `ONE_INFERENCE_TLS_CERT`: the server certificate chain (PEM).
    pub(crate) cert: PathBuf,
    /// `ONE_INFERENCE_TLS_KEY`: its key (PEM).
    pub(crate) key: PathBuf,
    /// `ONE_INFERENCE_CLIENT_CA`: the Instance CA (PEM, one or more certificates).
    pub(crate) client_ca: PathBuf,
    /// `ONE_INFERENCE_TRUST_DOMAIN`: default `one.ever.co`.
    pub(crate) trust_domain: String,
}

impl InstanceListenerConfig {
    /// The listener's configuration, or `None` when `ONE_INFERENCE_BIND` is not set.
    pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    /// As [`InstanceListenerConfig::from_env`], over any lookup (tests).
    pub(crate) fn from_lookup(
        get: &impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let names = [
            "ONE_INFERENCE_TLS_CERT",
            "ONE_INFERENCE_TLS_KEY",
            "ONE_INFERENCE_CLIENT_CA",
        ];
        let Some(bind) = set("ONE_INFERENCE_BIND") else {
            if let Some(stray) = names.iter().find(|n| set(n).is_some()) {
                anyhow::bail!("{stray} is set but ONE_INFERENCE_BIND is not: set both, or neither");
            }
            return Ok(None);
        };
        let need = |name: &str| {
            set(name).with_context(|| {
                format!("ONE_INFERENCE_BIND is set: {name} is required too (spec 017 decision 1)")
            })
        };
        Ok(Some(Self {
            bind: bind
                .parse()
                .context("ONE_INFERENCE_BIND must be an address such as 0.0.0.0:443")?,
            cert: need("ONE_INFERENCE_TLS_CERT")?.into(),
            key: need("ONE_INFERENCE_TLS_KEY")?.into(),
            client_ca: need("ONE_INFERENCE_CLIENT_CA")?.into(),
            trust_domain: set("ONE_INFERENCE_TRUST_DOMAIN")
                .unwrap_or_else(|| TRUST_DOMAIN.to_owned()),
        }))
    }

    /// The TLS configuration from the PEM files.
    pub(crate) fn tls(&self) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        let read =
            |path: &Path| std::fs::read(path).with_context(|| format!("read {}", path.display()));
        tls_config(
            &read(&self.cert)?,
            &read(&self.key)?,
            &read(&self.client_ca)?,
        )
    }
}

/// A TLS configuration that asks for a client certificate, verifies it against `client_ca`, and
/// accepts a connection without one (answered `401` at the HTTP layer).
pub(crate) fn tls_config(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca_pem: &[u8],
) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    // The tree carries two rustls providers; name one rather than rely on a process default.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<_, _>>()
        .context("the server certificate (PEM)")?;
    anyhow::ensure!(
        !certs.is_empty(),
        "the server certificate file holds no certificate"
    );
    let key = PrivateKeyDer::from_pem_slice(key_pem).context("the server key (PEM)")?;
    let mut roots = RootCertStore::empty();
    for ca in CertificateDer::pem_slice_iter(client_ca_pem) {
        roots
            .add(ca.context("the caller CA (PEM)")?)
            .context("the caller CA")?;
    }
    anyhow::ensure!(!roots.is_empty(), "the caller CA file holds no certificate");
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .allow_unauthenticated()
        .build()
        .context("the client certificate verifier")?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS versions")?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .context("the server certificate and key")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Who is on the other end of a connection.
#[derive(Debug, Clone)]
enum Peer {
    /// A caller certificate of this trust domain and environment.
    Caller(CallerIdentity),
    /// An instance certificate of this trust domain (the instance listener).
    Instance(InstanceIdentity),
    /// No usable certificate, and why.
    Refused(String),
}

/// What a listener accepts: callers (the platform listener) or instances (the instance listener).
#[derive(Debug, Clone)]
pub(crate) enum PeerMode {
    /// `spiffe://<trust domain>/caller/<caller>/<env>` for this environment.
    Caller {
        /// The trust domain.
        trust_domain: String,
        /// `dev`, `stage` or `prod`.
        env: String,
    },
    /// `spiffe://<trust domain>/instance/<id>`.
    Instance {
        /// The trust domain.
        trust_domain: String,
    },
}

fn classify(certs: Option<&[CertificateDer<'_>]>, mode: &PeerMode) -> Peer {
    match mode {
        PeerMode::Caller { trust_domain, env } => peer(certs, trust_domain, env),
        PeerMode::Instance { trust_domain } => instance_peer(certs, trust_domain),
    }
}

fn uri_sans(leaf: &CertificateDer<'_>) -> Option<Vec<String>> {
    let (_, cert) = x509_parser::parse_x509_certificate(leaf.as_ref()).ok()?;
    Some(
        cert.subject_alternative_name()
            .ok()
            .flatten()
            .map(|san| {
                san.value
                    .general_names
                    .iter()
                    .filter_map(|name| match name {
                        x509_parser::extensions::GeneralName::URI(uri) => Some((*uri).to_owned()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// The instance a certificate names: exactly one URI SAN `spiffe://<trust domain>/instance/<id>`
/// with a valid id.
fn instance_peer(certs: Option<&[CertificateDer<'_>]>, trust_domain: &str) -> Peer {
    let Some(leaf) = certs.and_then(<[CertificateDer<'_>]>::first) else {
        return Peer::Refused(
            "no client certificate: an instance certificate from Ever One's Instance CA is required"
                .to_owned(),
        );
    };
    let Some(uris) = uri_sans(leaf) else {
        return Peer::Refused("the client certificate cannot be read".to_owned());
    };
    let prefix = format!("spiffe://{trust_domain}/instance/");
    let ids: Vec<&str> = uris
        .iter()
        .filter_map(|u| u.strip_prefix(&prefix))
        .collect();
    match ids.as_slice() {
        [one] if ever_one_platform_api::ids::valid_id(one) => Peer::Instance(InstanceIdentity {
            instance_id: (*one).to_owned(),
        }),
        [] => Peer::Refused(format!(
            "the client certificate has no URI SAN spiffe://{trust_domain}/instance/<id>"
        )),
        [_] => Peer::Refused("the client certificate names an invalid instance id".to_owned()),
        _ => Peer::Refused("the client certificate names more than one instance".to_owned()),
    }
}

fn peer(certs: Option<&[CertificateDer<'_>]>, trust_domain: &str, env: &str) -> Peer {
    let Some(leaf) = certs.and_then(<[CertificateDer<'_>]>::first) else {
        return Peer::Refused(
            "no client certificate: a certificate from Ever One's caller CA is required".to_owned(),
        );
    };
    let Ok((_, cert)) = x509_parser::parse_x509_certificate(leaf.as_ref()) else {
        return Peer::Refused("the client certificate cannot be read".to_owned());
    };
    let uris: Vec<String> = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    x509_parser::extensions::GeneralName::URI(uri) => Some((*uri).to_owned()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    match caller_from_sans(uris.iter().map(String::as_str), trust_domain, env) {
        Ok(identity) => Peer::Caller(identity),
        Err(refusal) => Peer::Refused(refusal.to_string()),
    }
}

/// `401` for a connection without a usable caller; otherwise the caller goes into the request.
async fn require_caller(mut request: Request, next: Next) -> Response {
    match request.extensions().get::<Peer>().cloned() {
        Some(Peer::Caller(identity)) => {
            request.extensions_mut().insert(identity);
            next.run(request).await
        }
        Some(Peer::Refused(reason)) => Problem::unauthorized(reason).into_response(),
        Some(Peer::Instance(_)) | None => {
            Problem::unauthorized("no caller certificate").into_response()
        }
    }
}

/// `401` (in the model providers' JSON error shape) for a connection without a usable instance
/// certificate; otherwise the instance goes into the request.
async fn require_instance(mut request: Request, next: Next) -> Response {
    let refusal = match request.extensions().get::<Peer>().cloned() {
        Some(Peer::Instance(identity)) => {
            request.extensions_mut().insert(identity);
            return next.run(request).await;
        }
        Some(Peer::Refused(reason)) => reason,
        Some(Peer::Caller(_)) | None => "no instance certificate".to_owned(),
    };
    (
        axum::http::StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({ "error": "unauthorized", "detail": refusal })),
    )
        .into_response()
}

/// Every plugin's instance routes (spec 017 decision 1), under one `401` gate, a 32 MiB body
/// limit (long agent contexts) and a JSON `404`.
pub(crate) fn instance_router(composition: &Composition) -> Router {
    let mut merged = Router::new();
    for surface in &composition.surfaces {
        let Some(plugin_routes) = surface.instance_router() else {
            continue;
        };
        let id = surface.plugin();
        let granted = composition
            .host
            .plugins()
            .any(|p| p.manifest().id == id && p.manifest().grants(Capability::PlatformApi));
        if granted {
            merged = merged.merge(plugin_routes);
        } else {
            tracing::warn!(plugin = %id, "instance routes without the PlatformApi capability: not mounted");
        }
    }
    merged
        .fallback(|| async {
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({ "error": "not_found" })),
            )
        })
        .layer(middleware::from_fn(require_instance))
        .layer(DefaultBodyLimit::max(32 << 20))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
}

/// Every plugin's platform routes (those that declare `Capability::PlatformApi`), under one
/// `401` gate, a 1 MiB body limit and a problem `404`.
pub(crate) fn router(composition: &Composition) -> Router {
    let mut merged = Router::new();
    for surface in &composition.surfaces {
        let Some(plugin_routes) = surface.platform_router() else {
            continue;
        };
        let id = surface.plugin();
        let granted = composition
            .host
            .plugins()
            .any(|p| p.manifest().id == id && p.manifest().grants(Capability::PlatformApi));
        if granted {
            merged = merged.merge(plugin_routes);
        } else {
            tracing::warn!(plugin = %id, "platform routes without the PlatformApi capability: not mounted");
        }
    }
    merged
        .fallback(|| async { route_not_found() })
        .layer(middleware::from_fn(require_caller))
        .layer(DefaultBodyLimit::max(1 << 20))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
}

/// Connections the platform listener holds at once; one more is closed on accept.
const MAX_CONNECTIONS: usize = 1024;
/// Time to complete the TLS handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Time to send a request's headers (HTTP/1), and how long an idle connection waits for one.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection without a usable caller certificate is kept: long enough for its
/// `401` answers, not long enough to hold the listener's connections hostage.
const REFUSED_PEER_LIFETIME: Duration = Duration::from_secs(10);

/// Serves `router` over TLS on `listener` until `cancel` (the platform listener: callers).
pub(crate) async fn serve_on(
    listener: tokio::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
    router: Router,
    trust_domain: String,
    env: String,
    cancel: CancellationToken,
) {
    serve_with(
        listener,
        tls,
        router,
        PeerMode::Caller { trust_domain, env },
        cancel,
    )
    .await;
}

/// Serves `router` over TLS on `listener` until `cancel`, naming each connection's peer by `mode`.
pub(crate) async fn serve_with(
    listener: tokio::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
    router: Router,
    mode: PeerMode,
    cancel: CancellationToken,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (stream, remote) = tokio::select! {
            () = cancel.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    tracing::warn!(%error, "platform listener: accept");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            tracing::warn!(%remote, max = MAX_CONNECTIONS, "platform listener: at its connection limit");
            drop(stream);
            continue;
        };
        let (acceptor, router) = (acceptor.clone(), router.clone());
        let (mode, cancel) = (mode.clone(), cancel.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => tls,
                Ok(Err(error)) => {
                    tracing::debug!(%error, %remote, "platform listener: TLS handshake refused");
                    return;
                }
                Err(_) => return,
            };
            let peer = classify(tls.get_ref().1.peer_certificates(), &mode);
            let lifetime = match peer {
                Peer::Caller(_) | Peer::Instance(_) => None,
                Peer::Refused(_) => Some(REFUSED_PEER_LIFETIME),
            };
            let service = hyper::service::service_fn(
                move |mut request: hyper::Request<hyper::body::Incoming>| {
                    request.extensions_mut().insert(peer.clone());
                    let mut router = router.clone();
                    async move {
                        let response =
                            tower::Service::call(&mut router, request.map(axum::body::Body::new))
                                .await;
                        Ok::<_, Infallible>(response.unwrap_or_else(|never| match never {}))
                    }
                },
            );
            let mut builder =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
            builder
                .http1()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .keep_alive(lifetime.is_none());
            builder
                .http2()
                .timer(hyper_util::rt::TokioTimer::new())
                .keep_alive_interval(HEADER_READ_TIMEOUT);
            let connection =
                builder.serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(tls), service);
            let expiry = async {
                match lifetime {
                    Some(lifetime) => tokio::time::sleep(lifetime).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = connection => {}
                () = expiry => {}
                () = cancel.cancelled() => {}
            }
        });
    }
}

/// Starts the listener when `ONE_PLATFORM_BIND` is set.
pub(crate) async fn start(
    config: &ListenerConfig,
    composition: &Composition,
    cancel: CancellationToken,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let tls = config.tls()?;
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("bind the platform listener on {}", config.bind))?;
    let routes = router(composition);
    tracing::info!(
        bind = %config.bind,
        env = %config.env,
        trust_domain = %config.trust_domain,
        "ever-one platform: platform listener (mTLS, caller certificates) serving"
    );
    Ok(tokio::spawn(serve_on(
        listener,
        tls,
        routes,
        config.trust_domain.clone(),
        config.env.clone(),
        cancel,
    )))
}

/// Starts the instance listener when `ONE_INFERENCE_BIND` is set (spec 017 decision 1).
pub(crate) async fn start_instance(
    config: &InstanceListenerConfig,
    composition: &Composition,
    cancel: CancellationToken,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let tls = config.tls()?;
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("bind the instance listener on {}", config.bind))?;
    let routes = instance_router(composition);
    tracing::info!(
        bind = %config.bind,
        trust_domain = %config.trust_domain,
        "ever-one platform: inference listener (mTLS, instance certificates) serving"
    );
    Ok(tokio::spawn(serve_with(
        listener,
        tls,
        routes,
        PeerMode::Instance {
            trust_domain: config.trust_domain.clone(),
        },
        cancel,
    )))
}

// ── the development CA ─────────────────────────────────────────────────────────────────────

/// A development CA: one CA signs the listener's server certificate and every caller's client
/// certificate. For this machine only.
pub(crate) struct DevCa {
    issuer: CertifiedIssuer<'static, KeyPair>,
}

/// A certificate and its key, PEM.
#[derive(Debug, Clone)]
pub(crate) struct Issued {
    pub(crate) cert_pem: String,
    pub(crate) key_pem: String,
}

impl DevCa {
    /// A fresh CA.
    pub(crate) fn new(name: &str) -> anyhow::Result<Self> {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, name);
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(365);
        Ok(Self {
            issuer: CertifiedIssuer::self_signed(params, KeyPair::generate()?)?,
        })
    }

    /// The CA certificate (PEM).
    pub(crate) fn pem(&self) -> String {
        self.issuer.pem()
    }

    /// The CA key (PEM): to sign more certificates later; keep it on this machine.
    pub(crate) fn key_pem(&self) -> String {
        self.issuer.key().serialize_pem()
    }

    fn leaf(
        &self,
        sans: Vec<SanType>,
        usage: ExtendedKeyUsagePurpose,
        days: i64,
        cn: &str,
    ) -> anyhow::Result<Issued> {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;
        params.subject_alt_names = sans;
        params.extended_key_usages = vec![usage];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        // Strict verifiers (OpenSSL's X509_STRICT, Python 3.13+) require the AKI on a leaf.
        params.use_authority_key_identifier_extension = true;
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(days);
        let key = KeyPair::generate()?;
        let cert = params.signed_by(&key, &self.issuer)?;
        Ok(Issued {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        })
    }

    /// The listener's server certificate for `hosts` (DNS names or IP addresses).
    pub(crate) fn server(&self, hosts: &[String]) -> anyhow::Result<Issued> {
        let sans = hosts
            .iter()
            .map(|h| match h.parse::<std::net::IpAddr>() {
                Ok(ip) => Ok(SanType::IpAddress(ip)),
                Err(_) => Ia5String::try_from(h.as_str()).map(SanType::DnsName),
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.leaf(
            sans,
            ExtendedKeyUsagePurpose::ServerAuth,
            365,
            "ever-one platform listener (dev)",
        )
    }

    /// A caller's client certificate: URI SAN `spiffe://<trust domain>/caller/<caller>/<env>`,
    /// 30 days (PS §2A.1).
    pub(crate) fn caller(
        &self,
        trust_domain: &str,
        caller: &str,
        env: &str,
    ) -> anyhow::Result<Issued> {
        anyhow::ensure!(
            valid_caller_name(caller),
            "caller `{caller}` must match [a-z][a-z0-9-]{{0,31}}"
        );
        let uri = Ia5String::try_from(caller_spiffe_id(trust_domain, caller, env))?;
        self.leaf(
            vec![SanType::URI(uri)],
            ExtendedKeyUsagePurpose::ClientAuth,
            30,
            caller,
        )
    }
}

/// `ever-one platform …`.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Write a development CA, a listener certificate and one client certificate per caller
    /// (for this machine only; production certificates come from OpenBao's `pki_callers`).
    DevCa {
        /// Where to write the files.
        #[arg(long, default_value = ".platform-dev-ca")]
        out: PathBuf,
        /// The callers, comma-separated.
        #[arg(long, default_value = "ever-ops", value_delimiter = ',')]
        callers: Vec<String>,
        /// The environment the certificates are for.
        #[arg(long, default_value = "dev")]
        env: String,
        /// The trust domain.
        #[arg(long, default_value = TRUST_DOMAIN)]
        trust_domain: String,
        /// The listener's host names or addresses, comma-separated.
        #[arg(long, default_value = "localhost,127.0.0.1", value_delimiter = ',')]
        hosts: Vec<String>,
    },
    /// Print a platform API document: `provisioner`, `inference`, `runtime` or `frames`.
    Openapi {
        /// Which document.
        #[arg(long, default_value = "provisioner")]
        api: String,
    },
    /// Print the tailnet policy (`HuJSON`) generated from the tenants file (spec 015 decision 25);
    /// with `--check`, compare it with the checked-in policy instead and fail on a difference.
    TailscalePolicy {
        /// The tenants file.
        #[arg(long, default_value = "deploy/tailscale/providers.json")]
        providers: PathBuf,
        /// The checked-in policy to compare with.
        #[arg(long)]
        check: Option<PathBuf>,
    },
}

fn write_secret(path: &Path, contents: &str) -> anyhow::Result<()> {
    std::fs::write(path, contents).with_context(|| format!("write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 600 {}", path.display()))?;
    }
    Ok(())
}

/// Runs `ever-one platform <action>`; returns what to print on stdout.
pub(crate) fn command(action: Action) -> anyhow::Result<String> {
    match action {
        Action::DevCa {
            out,
            callers,
            env,
            trust_domain,
            hosts,
        } => {
            std::fs::create_dir_all(&out).with_context(|| format!("create {}", out.display()))?;
            let ca = DevCa::new("ever-one platform dev CA (this machine only)")?;
            std::fs::write(out.join("ca.pem"), ca.pem())?;
            write_secret(&out.join("ca.key"), &ca.key_pem())?;
            let server = ca.server(&hosts)?;
            std::fs::write(out.join("server.pem"), &server.cert_pem)?;
            write_secret(&out.join("server.key"), &server.key_pem)?;
            let mut lines = vec![
                "# A development CA: for this machine only, never production.".to_owned(),
                format!("ONE_PLATFORM_TLS_CERT={}", out.join("server.pem").display()),
                format!("ONE_PLATFORM_TLS_KEY={}", out.join("server.key").display()),
                format!("ONE_PLATFORM_CLIENT_CA={}", out.join("ca.pem").display()),
                format!("ONE_PLATFORM_ENV={env}"),
                format!("ONE_PLATFORM_TRUST_DOMAIN={trust_domain}"),
                "ONE_PLATFORM_BIND=127.0.0.1:9443".to_owned(),
            ];
            for caller in &callers {
                let issued = ca.caller(&trust_domain, caller, &env)?;
                std::fs::write(out.join(format!("caller-{caller}.pem")), &issued.cert_pem)?;
                write_secret(&out.join(format!("caller-{caller}.key")), &issued.key_pem)?;
                lines.push(format!(
                    "# {caller}: --cert {} --key {} --cacert {}",
                    out.join(format!("caller-{caller}.pem")).display(),
                    out.join(format!("caller-{caller}.key")).display(),
                    out.join("ca.pem").display()
                ));
            }
            Ok(lines.join("\n"))
        }
        Action::Openapi { api } => {
            let doc = match api.as_str() {
                "provisioner" => {
                    serde_json::to_value(ever_one_platform_api::openapi::provisioner_v1())?
                }
                "inference" => {
                    serde_json::to_value(ever_one_platform_api::openapi::inference_control_v1())?
                }
                "runtime" => serde_json::to_value(ever_one_instance_proto::openapi::runtime_v1())?,
                "frames" => ever_one_instance_proto::openapi::frames_v1(),
                other => anyhow::bail!(
                    "unknown API `{other}`: provisioner, inference, runtime or frames"
                ),
            };
            Ok(serde_json::to_string_pretty(&doc)?)
        }
        Action::TailscalePolicy { providers, check } => {
            tailscale_policy(&providers, check.as_deref())
        }
    }
}

#[cfg(feature = "plugin-provisioner")]
fn tailscale_policy(providers: &Path, check: Option<&Path>) -> anyhow::Result<String> {
    use ever_one_plugin_provisioner::tailnet::{Providers, render};
    let text = std::fs::read_to_string(providers)
        .with_context(|| format!("read {}", providers.display()))?;
    let parsed: Providers =
        serde_json::from_str(&text).with_context(|| format!("parse {}", providers.display()))?;
    parsed
        .validate()
        .map_err(|e| anyhow::anyhow!("{}: {e}", providers.display()))?;
    let policy = render(&parsed);
    if let Some(path) = check {
        let current =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        anyhow::ensure!(
            current.replace("\r\n", "\n").trim_end() == policy.trim_end(),
            "{} is not what {} generates: run `ever-one platform tailscale-policy > {}`",
            path.display(),
            providers.display(),
            path.display()
        );
        return Ok(format!(
            "{} matches {}",
            path.display(),
            providers.display()
        ));
    }
    Ok(policy.trim_end().to_owned())
}

#[cfg(not(feature = "plugin-provisioner"))]
fn tailscale_policy(_providers: &Path, _check: Option<&Path>) -> anyhow::Result<String> {
    anyhow::bail!("this build has no provisioner plugin")
}

#[cfg(test)]
mod tests {
    use super::{
        DevCa, InstanceListenerConfig, ListenerConfig, Peer, instance_peer, peer, tls_config,
    };
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject as _;

    #[test]
    fn the_listener_is_configured_all_or_nothing() {
        let none = ListenerConfig::from_lookup(&|_| None).expect("ok");
        assert!(none.is_none());
        let stray =
            ListenerConfig::from_lookup(&|n| (n == "ONE_PLATFORM_ENV").then(|| "dev".to_owned()));
        assert!(stray.is_err(), "a stray variable fails the boot");
        let partial = ListenerConfig::from_lookup(&|n| {
            (n == "ONE_PLATFORM_BIND").then(|| "127.0.0.1:9443".to_owned())
        });
        assert!(partial.is_err(), "the bind alone is not enough");
        let full = ListenerConfig::from_lookup(&|n| {
            Some(
                match n {
                    "ONE_PLATFORM_BIND" => "127.0.0.1:9443",
                    "ONE_PLATFORM_ENV" => "dev",
                    "ONE_PLATFORM_TRUST_DOMAIN" => return None,
                    _ => "x.pem",
                }
                .to_owned(),
            )
        })
        .expect("ok")
        .expect("configured");
        assert_eq!(full.trust_domain, "one.ever.co");
        let typo = ListenerConfig::from_lookup(&|n| {
            Some(
                match n {
                    "ONE_PLATFORM_BIND" => "127.0.0.1:9443",
                    "ONE_PLATFORM_ENV" => "production",
                    "ONE_PLATFORM_TRUST_DOMAIN" => return None,
                    _ => "x.pem",
                }
                .to_owned(),
            )
        });
        assert!(
            typo.is_err(),
            "an environment other than dev, stage or prod fails the boot"
        );
    }

    #[test]
    fn dev_certificates_build_a_tls_config_and_name_the_caller() {
        let ca = DevCa::new("test").expect("ca");
        let server = ca
            .server(&["localhost".to_owned(), "127.0.0.1".to_owned()])
            .expect("server");
        assert!(
            tls_config(
                server.cert_pem.as_bytes(),
                server.key_pem.as_bytes(),
                ca.pem().as_bytes()
            )
            .is_ok()
        );
        let caller = ca.caller("one.ever.co", "ever-ops", "dev").expect("caller");
        let der = CertificateDer::from_pem_slice(caller.cert_pem.as_bytes()).expect("der");
        match peer(Some(std::slice::from_ref(&der)), "one.ever.co", "dev") {
            Peer::Caller(identity) => assert_eq!(identity.caller, "ever-ops"),
            other => panic!("refused: {other:?}"),
        }
        assert!(
            matches!(
                instance_peer(Some(std::slice::from_ref(&der)), "one.ever.co"),
                Peer::Refused(_)
            ),
            "a caller certificate is not an instance"
        );
        assert!(
            matches!(peer(Some(&[der]), "one.ever.co", "prod"), Peer::Refused(_)),
            "another env"
        );
        assert!(
            matches!(peer(None, "one.ever.co", "dev"), Peer::Refused(_)),
            "no certificate"
        );
        let server_der = CertificateDer::from_pem_slice(server.cert_pem.as_bytes()).expect("der");
        assert!(
            matches!(
                peer(Some(&[server_der]), "one.ever.co", "dev"),
                Peer::Refused(_)
            ),
            "not a caller SAN"
        );
    }

    #[test]
    fn the_instance_listener_is_configured_all_or_nothing() {
        assert!(
            InstanceListenerConfig::from_lookup(&|_| None)
                .expect("ok")
                .is_none()
        );
        assert!(
            InstanceListenerConfig::from_lookup(&|n| {
                (n == "ONE_INFERENCE_CLIENT_CA").then(|| "ca.pem".to_owned())
            })
            .is_err(),
            "a stray variable fails the boot"
        );
        let full = InstanceListenerConfig::from_lookup(&|n| {
            Some(
                match n {
                    "ONE_INFERENCE_BIND" => "127.0.0.1:9448",
                    "ONE_INFERENCE_TRUST_DOMAIN" => return None,
                    _ => "x.pem",
                }
                .to_owned(),
            )
        })
        .expect("ok")
        .expect("configured");
        assert_eq!(full.trust_domain, "one.ever.co");
    }

    #[test]
    fn an_instance_certificate_names_its_instance() {
        let ca = ever_one_instance_fakes::DevCa::new().expect("ca");
        let (cert, _key) = ca
            .issue_instance("ins-7", std::time::Duration::from_secs(3600))
            .expect("issue");
        let der = CertificateDer::from_pem_slice(cert.as_bytes()).expect("der");
        match instance_peer(Some(std::slice::from_ref(&der)), "one.ever.co") {
            Peer::Instance(identity) => assert_eq!(identity.instance_id, "ins-7"),
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(
                instance_peer(Some(std::slice::from_ref(&der)), "other.example"),
                Peer::Refused(_)
            ),
            "another trust domain"
        );
        assert!(matches!(
            instance_peer(None, "one.ever.co"),
            Peer::Refused(_)
        ));
    }
}
