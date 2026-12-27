//! TLS serving for the fakes: a rustls acceptor and hyper per connection (with upgrades, for the
//! link), the peer's instance id put into every request — the pattern of the server's platform
//! listener. No timeouts: tests may run under a paused tokio clock.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context as _;
use axum::Router;
use tokio_util::sync::CancellationToken;

use crate::ca::instance_id_of;

/// The instance the connection's client certificate names (`None`: no certificate, or one without
/// an instance SPIFFE URI SAN). Inserted into every request's extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInstance(pub Option<String>);

/// Stops a server when the last handle to its fake is dropped.
#[derive(Debug)]
pub(crate) struct ServerGuard(pub(crate) CancellationToken);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Binds `127.0.0.1:0` (an ephemeral port) for a fake.
pub(crate) async fn bind_loopback() -> anyhow::Result<(tokio::net::TcpListener, SocketAddr)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind 127.0.0.1:0")?;
    let local = listener.local_addr()?;
    Ok((listener, local))
}

/// Serves `router` over TLS on `listener` until the returned guard drops.
pub(crate) fn serve_tls(
    listener: tokio::net::TcpListener,
    config: Arc<rustls::ServerConfig>,
    router: Router,
) -> ServerGuard {
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    tokio::spawn(async move {
        loop {
            let stream = tokio::select! {
                () = token.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        tracing::debug!(%error, "fake: accept");
                        continue;
                    }
                },
            };
            let (acceptor, router, token) = (acceptor.clone(), router.clone(), token.clone());
            tokio::spawn(async move {
                let tls = match acceptor.accept(stream).await {
                    Ok(tls) => tls,
                    Err(error) => {
                        tracing::debug!(%error, "fake: TLS handshake refused");
                        return;
                    }
                };
                let peer = PeerInstance(
                    tls.get_ref()
                        .1
                        .peer_certificates()
                        .and_then(|certs| certs.first())
                        .and_then(|leaf| instance_id_of(leaf.as_ref())),
                );
                let service = hyper::service::service_fn(
                    move |mut request: hyper::Request<hyper::body::Incoming>| {
                        request.extensions_mut().insert(peer.clone());
                        let mut router = router.clone();
                        async move {
                            let response = tower::Service::call(
                                &mut router,
                                request.map(axum::body::Body::new),
                            )
                            .await;
                            Ok::<_, Infallible>(response.unwrap_or_else(|never| match never {}))
                        }
                    },
                );
                let builder = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                );
                let connection = builder
                    .serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(tls), service);
                tokio::select! {
                    _ = connection => {}
                    () = token.cancelled() => {}
                }
            });
        }
    });
    ServerGuard(cancel)
}
