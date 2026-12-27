//! The services listener (spec 088 decision 7): the key set alone, for the apps on the networks
//! the gateway joins (as `gateway.ever.internal` on a node). It answers `GET` on
//! [`KEY_SET_PATH`] as the home answers it, through the core, and a plain 404 to anything else.
//! Nothing of the request but its method and path is read: the core sees the home as its host and
//! no other field. One address holds at most a [`PEER_SHARE`]th of the listener's connections, so
//! that one app cannot keep the key set from the others.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use ever_one_app_gateway_core::Peer;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{Ctx, Out, ServeError, Services, handle};

/// The one path the services listener answers: the gateway's key set.
pub const KEY_SET_PATH: &str = "/.well-known/ever-apps/jwks.json";

/// One address holds at most this share of the listener's connections (at least one). It bounds
/// one container, not several: four addresses can still hold every place, so the listener's own
/// cap on connections is the real limit, and this share keeps one app's container from taking
/// them all alone.
pub(crate) const PEER_SHARE: usize = 4;

/// The connections of each address at once.
struct Peers {
    by_address: Mutex<HashMap<IpAddr, usize>>,
    most: usize,
}

impl Peers {
    fn new(connections: usize) -> Arc<Self> {
        Arc::new(Self {
            by_address: Mutex::default(),
            most: (connections / PEER_SHARE).max(1),
        })
    }

    /// A place of `address`, unless it holds its share already.
    fn take(self: &Arc<Self>, address: IpAddr) -> Option<PeerPlace> {
        let mut by_address = self
            .by_address
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let held = by_address.entry(address).or_default();
        if *held >= self.most {
            return None;
        }
        *held += 1;
        Some(PeerPlace {
            peers: Arc::clone(self),
            address,
        })
    }
}

/// A connection's place among its address's; given back when it ends.
struct PeerPlace {
    peers: Arc<Peers>,
    address: IpAddr,
}

impl Drop for PeerPlace {
    fn drop(&mut self) {
        let mut by_address = self
            .peers
            .by_address
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = by_address.get_mut(&self.address) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                by_address.remove(&self.address);
            }
        }
    }
}

/// The services listener's socket and its home as a field, opened before the program begins.
pub(super) async fn open(
    services: Option<Services>,
) -> Result<Option<(TcpListener, HeaderValue)>, ServeError> {
    let Some(services) = services else {
        return Ok(None);
    };
    let home = HeaderValue::from_str(&services.home).map_err(|_| {
        ServeError::Services(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the home is no host",
        ))
    })?;
    let listener = TcpListener::bind(services.address)
        .await
        .map_err(ServeError::Services)?;
    Ok(Some((listener, home)))
}

/// Serves on `listener` until the drain; says the address it has.
pub(super) fn serve(
    ctx: &Arc<Ctx>,
    listener: TcpListener,
    home: HeaderValue,
    draining: &CancellationToken,
) -> Result<SocketAddr, ServeError> {
    let bound = listener.local_addr().map_err(ServeError::Services)?;
    ctx.tasks
        .spawn(accept(Arc::clone(ctx), listener, home, draining.clone()));
    Ok(bound)
}

/// Takes the services listener's connections until the drain.
async fn accept(
    ctx: Arc<Ctx>,
    listener: TcpListener,
    home: HeaderValue,
    draining: CancellationToken,
) {
    let room = Arc::new(Semaphore::new(ctx.limits.connections));
    let peers = Peers::new(ctx.limits.connections);
    loop {
        let Ok(place) = Arc::clone(&room).acquire_owned().await else {
            return;
        };
        let accepted = tokio::select! {
            () = draining.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, address)) => {
                let Some(share) = peers.take(address.ip()) else {
                    tracing::debug!(
                        "an app holds its share of the services listener; one more is closed"
                    );
                    drop(stream);
                    continue;
                };
                let peer = Peer::Address(address.ip().to_string());
                let ctx2 = Arc::clone(&ctx);
                let home = home.clone();
                ctx.tasks.spawn(connection(
                    ctx2,
                    stream,
                    peer,
                    home,
                    draining.clone(),
                    (place, share),
                ));
            }
            Err(error) => {
                tracing::warn!(%error, "a connection to the services listener was not taken");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// One connection: HTTP/1.1 with the front's limits on the head, until it closes or the drain.
async fn connection(
    ctx: Arc<Ctx>,
    stream: TcpStream,
    peer: Peer,
    home: HeaderValue,
    draining: CancellationToken,
    _places: (OwnedSemaphorePermit, PeerPlace),
) {
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(ctx.limits.head_time)
        .max_header_size(ctx.limits.head_bytes)
        .max_headers(ctx.limits.head_fields);
    let service = {
        let ctx = Arc::clone(&ctx);
        hyper::service::service_fn(move |request| {
            let ctx = Arc::clone(&ctx);
            let peer = peer.clone();
            let home = home.clone();
            async move { Ok::<_, Infallible>(answer(&ctx, peer, &home, request).await) }
        })
    };
    let served = builder.serve_connection(TokioIo::new(stream), service);
    tokio::pin!(served);
    let done = tokio::select! {
        done = served.as_mut() => done,
        () = draining.cancelled() => {
            served.as_mut().graceful_shutdown();
            tokio::select! {
                done = served.as_mut() => done,
                () = ctx.cut.cancelled() => return,
            }
        }
        () = ctx.cut.cancelled() => return,
    };
    if let Err(error) = done {
        tracing::debug!(%error, "a connection to the services listener ended");
    }
}

/// The key set, asked as the home is asked for it; a plain 404 for anything else.
async fn answer(
    ctx: &Arc<Ctx>,
    peer: Peer,
    home: &HeaderValue,
    request: Request<Incoming>,
) -> Response<Out> {
    if !is_key_set(request.method(), request.uri()) {
        return nothing();
    }
    handle(ctx, peer, as_home(home, request)).await
}

/// The request as the core gets it: the key set's path, the home as its host, and no other field.
fn as_home<B>(home: &HeaderValue, request: Request<B>) -> Request<B> {
    let (mut parts, body) = request.into_parts();
    let mut fields = HeaderMap::new();
    fields.insert(header::HOST, home.clone());
    parts.headers = fields;
    parts.uri = Uri::from_static(KEY_SET_PATH);
    Request::from_parts(parts, body)
}

/// `GET` on [`KEY_SET_PATH`], with no query and no other form of target.
fn is_key_set(method: &Method, uri: &Uri) -> bool {
    method == Method::GET
        && uri.scheme().is_none()
        && uri.authority().is_none()
        && uri.path() == KEY_SET_PATH
        && uri.query().is_none()
}

fn nothing() -> Response<Out> {
    let mut answer = Response::new(Full::new(Bytes::new()).map_err(Into::into).boxed_unsync());
    *answer.status_mut() = StatusCode::NOT_FOUND;
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The core sees the home and the path, and none of the fields the
    /// request came with.
    #[test]
    fn the_core_sees_the_home_and_no_field_of_the_request() {
        let home = HeaderValue::from_static("apps.example.com");
        let request = Request::builder()
            .method(Method::GET)
            .uri(KEY_SET_PATH)
            .header(header::HOST, "notes.example.com")
            .header(header::COOKIE, "ever_gate=1")
            .header("x-forwarded-for", "10.9.9.9")
            .header(header::AUTHORIZATION, "Bearer x")
            .body(())
            .unwrap();
        let seen = as_home(&home, request);
        assert_eq!(seen.method(), Method::GET);
        assert_eq!(seen.uri(), KEY_SET_PATH);
        let fields: Vec<_> = seen.headers().iter().collect();
        assert_eq!(fields, [(&header::HOST, &home)]);
    }

    /// One address holds at most its share; its places come back when its
    /// connections end, and another address has its own.
    #[test]
    fn an_address_holds_its_share_of_the_connections() {
        let peers = Peers::new(8);
        let one: IpAddr = [10, 0, 0, 1].into();
        let other: IpAddr = [10, 0, 0, 2].into();
        let held: Vec<_> = (0..2).map(|_| peers.take(one).unwrap()).collect();
        assert!(peers.take(one).is_none(), "8 / 4 = 2 places");
        let theirs = peers.take(other).unwrap();
        drop(held);
        assert!(peers.take(one).is_some(), "the places came back");
        drop(theirs);
        assert!(Peers::new(1).take(one).is_some(), "at least one place");
        assert!(
            peers
                .by_address
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn only_a_get_of_the_key_set_is_asked_on() {
        let get = |target: &str| is_key_set(&Method::GET, &target.parse().unwrap());
        assert!(get(KEY_SET_PATH));
        for other in [
            "/authorize",
            "/",
            "/.well-known/ever-apps/jwks.json?x=1",
            "/.well-known/ever-apps/jwks.json/",
            "/.well-known/ever-apps/../ever-apps/jwks.json",
            "http://apps.example.com/.well-known/ever-apps/jwks.json",
        ] {
            assert!(!get(other), "{other}");
        }
        for method in [Method::POST, Method::HEAD, Method::PUT, Method::OPTIONS] {
            assert!(
                !is_key_set(&method, &KEY_SET_PATH.parse().unwrap()),
                "{method}"
            );
        }
    }
}
