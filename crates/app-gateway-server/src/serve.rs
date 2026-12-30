//! `ever-app-gateway serve` (spec 088): the listener in front, the strict reading of a request head,
//! the way to the app with bodies streamed both ways, `WebSockets`, the questions to the core while something
//! stays open, the limits, and the drain when a new copy takes over (decision 11).
//!
//! It reads no request itself and decides nothing: every request goes to the core as an [`Event`], and what
//! the core decides is carried out (decision 5).

pub(crate) mod app;
mod local;
mod switcher;
pub use local::{AssetLookup, LocalAsset, LocalSite};
pub use switcher::{LocalSwitcher, SelectionRequest};
mod copies;
mod head;
mod limits;
mod open;
mod pool;
mod services;
#[cfg(unix)]
mod socket;

use std::convert::Infallible;
use std::error::Error;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ever_one_app_gateway_core::{
    Decision, Event, Head, Millis, Part, Peer, Reply, Unanswered, unanswered,
};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Body as _, Incoming};
use hyper::http::{Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use ring::rand::{SecureRandom as _, SystemRandom};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub use limits::*;
pub use open::Ended;
pub use services::KEY_SET_PATH;
#[cfg(unix)]
pub use socket::{SOCKET_FOLDER_MOST, SOCKET_MODE};

use crate::shell::{Outside, Shell};

/// The body of every answer of the front listener.
pub type Out = UnsyncBoxBody<Bytes, Box<dyn Error + Send + Sync>>;

/// The time as milliseconds since 1970. A test gives its own.
pub type Clock = Arc<dyn Fn() -> Millis + Send + Sync>;

/// The clock of the computer.
#[must_use]
pub fn system_clock() -> Clock {
    Arc::new(|| {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        since.map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
    })
}

/// Where the front listener listens (decision 7): a port, or a local socket that only the entry in front can
/// open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    /// An address and port.
    Port(SocketAddr),
    /// A local socket at this path.
    #[cfg(unix)]
    Socket(PathBuf),
}

/// The services listener (decision 7): only the key set, for the apps on the networks the
/// gateway joins; on a node, inside the gateway's container and on no port of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Services {
    /// Where it listens.
    pub address: SocketAddr,
    /// The gateway's home: the host the key set is asked under.
    pub home: String,
}

/// What the program needs besides its copy of the core.
pub struct Serve {
    /// The loop around the core.
    pub shell: Arc<Shell>,
    /// Its limits.
    pub limits: Limits,
    /// Its clock.
    pub clock: Clock,
    /// Where this program reaches the apps of a document's ports (`Upstream::Port`).
    pub apps: Apps,
    /// Where the daily copies of a file store go (decision 19), on a node: a folder of the platform's
    /// state. None: no copies.
    pub copies: Option<PathBuf>,
}

/// Where the apps of a document's ports are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Apps {
    /// On this host: a plain process, or a person's own computer.
    Host(String),
    /// Behind the edge proxy's inner listener on a node (decision 8), a local socket: it has each app's
    /// upstreams, and the core names the app's route in every request.
    #[cfg(unix)]
    Inner(PathBuf),
}

impl std::fmt::Debug for Serve {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Serve")
            .field("limits", &self.limits)
            .field("apps", &self.apps)
            .field("copies", &self.copies)
            .finish_non_exhaustive()
    }
}

/// What every connection shares.
/// Private transport for exactly one worker. The control for test people is
/// optional and is never opened for an installed release.
pub struct LocalWorker {
    switcher: Option<LocalSwitcher>,
    pub(super) key: header::HeaderValue,
}

impl LocalWorker {
    /// Give the trusted runtime wrapper a separate one-run transport key.
    ///
    /// # Errors
    /// The system random source failed or the key could not be encoded.
    pub fn open(switcher: Option<LocalSwitcher>) -> Result<(Self, String), ServeError> {
        let value = ever_one_crypto::random_key()
            .map_err(|_| ServeError::Unsafe("no worker random source".into()))?;
        let mut key = header::HeaderValue::from_str(&value)
            .map_err(|_| ServeError::Unsafe("invalid worker key".into()))?;
        key.set_sensitive(true);
        Ok((Self { switcher, key }, value))
    }
}

pub(crate) struct Ctx {
    local: Option<LocalSite>,
    local_process: bool,
    worker: Option<LocalWorker>,
    pub(crate) shell: Arc<Shell>,
    pub(crate) limits: Limits,
    pub(crate) clock: Clock,
    pub(crate) apps: Apps,
    pub(crate) copies: Option<PathBuf>,
    /// Every task of the program but the timer, so that the drain can wait for them.
    pub(crate) tasks: TaskTracker,
    /// When this is cancelled everything that is still open ends at once.
    pub(crate) cut: CancellationToken,
    /// The connections to the apps that are kept.
    pub(crate) pool: Arc<pool::Pool>,
    random: SystemRandom,
}

/// A program that serves.
#[derive(Debug)]
pub struct Running {
    pub(crate) context: std::sync::Weak<Ctx>,
    /// Where the front listener listens; for a port, the one it got.
    pub front: Listen,
    /// Where the services listener listens, when there is one; the port it got.
    pub services: Option<SocketAddr>,
    limits: Limits,
    tasks: TaskTracker,
    /// Cancelled: no new connection, and an idle one closes.
    draining: CancellationToken,
    cut: CancellationToken,
    pool: Arc<pool::Pool>,
    timer: tokio::task::JoinHandle<()>,
}

/// How the drain went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drained {
    /// Everything was done before the limit of the drain.
    pub clean: bool,
}

/// Why the program could not begin.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// The listener could not be opened.
    #[error("the front listener does not open: {0}")]
    Listen(#[from] std::io::Error),
    /// The socket of the machine would let others in as the entry in front (Unix).
    #[error("the front listener is not safe: {0}")]
    Unsafe(String),
    /// The services listener could not be opened, or its home is no host.
    #[error("the services listener does not open: {0}")]
    Services(std::io::Error),
}

impl Serve {
    /// Begins: keys sealed again where a new sealing key came, the first minute of the core (keys and the
    /// policy that the store has; tried again while the store is away), then the front listener. Ready means
    /// that this has returned (decision 11).
    ///
    /// # Errors
    /// [`ServeError`]: the listener does not open.
    pub async fn start(self, front: Listen) -> Result<Running, ServeError> {
        self.start_serving(front, None).await
    }

    /// [`Serve::start`], and the services listener when `services` names it (decision 7).
    ///
    /// # Errors
    /// [`ServeError`]: a listener does not open.
    pub async fn start_serving(
        self,
        front: Listen,
        services: Option<Services>,
    ) -> Result<Running, ServeError> {
        self.begin(front, services, None, None).await
    }

    /// Serve an embedded static App behind the same gateway, without an extra reachable port.
    /// The caller reserves the loopback port before creating the signed local policy.
    ///
    /// # Errors
    /// Refuses a non-loopback listener or a gateway that cannot start.
    pub async fn start_local(
        self,
        listener: TcpListener,
        site: LocalSite,
    ) -> Result<Running, ServeError> {
        let address = listener.local_addr()?;
        if !address.ip().is_loopback() {
            return Err(ServeError::Unsafe("local apps require loopback".to_owned()));
        }
        self.begin(
            Listen::Port(address),
            None,
            Some((listener, Some(site))),
            None,
        )
        .await
    }

    /// Reserve the browser port before signing a local policy for a worker.
    /// The worker itself receives traffic only over the supplied private socket.
    ///
    /// # Errors
    /// A non-loopback front, missing Unix socket or gateway startup failure.
    #[cfg(unix)]
    pub async fn start_local_process(self, listener: TcpListener) -> Result<Running, ServeError> {
        self.start_worker(listener, None).await
    }

    /// Serve an optional development selector only on the local worker's gateway.
    ///
    /// # Errors
    /// The listener must be loopback and the selector requires a preview shell.
    #[cfg(unix)]
    pub async fn start_worker(
        self,
        listener: TcpListener,
        worker: Option<LocalWorker>,
    ) -> Result<Running, ServeError> {
        if worker.as_ref().is_some_and(|w| w.switcher.is_some()) && !self.shell.is_preview() {
            return Err(ServeError::Unsafe("development preview required".into()));
        }
        let address = listener.local_addr()?;
        if !address.ip().is_loopback() || !matches!(self.apps, Apps::Inner(_)) {
            return Err(ServeError::Unsafe(
                "local workers require loopback and a private socket".to_owned(),
            ));
        }
        self.begin(Listen::Port(address), None, Some((listener, None)), worker)
            .await
    }

    async fn begin(
        self,
        front: Listen,
        services: Option<Services>,
        embedded: Option<(TcpListener, Option<LocalSite>)>,
        worker: Option<LocalWorker>,
    ) -> Result<Running, ServeError> {
        let (reserved, local) = embedded.unzip();
        let services = services::open(services).await?;
        match self.shell.seal_again().await {
            Ok(0) => {}
            Ok(sealed) => tracing::info!(sealed, "values sealed with the newest key"),
            Err(error) => {
                tracing::warn!(%error, "values not sealed again; the next start tries it");
            }
        }
        loop {
            match self
                .shell
                .event(Event::Timer, (self.clock)(), &mut crate::shell::Nothing)
                .await
            {
                Ok(decision) => {
                    tracing::info!(?decision, "the first minute is done");
                    break;
                }
                Err(error) => {
                    tracing::warn!(%error, "no first minute yet; again soon");
                    tokio::time::sleep(self.limits.start_again).await;
                }
            }
        }
        let ctx = Arc::new(Ctx {
            local_process: matches!(local, Some(None)),
            local: local.flatten(),
            worker,
            shell: self.shell,
            limits: self.limits.clone(),
            clock: self.clock,
            apps: self.apps,
            copies: self.copies,
            tasks: TaskTracker::new(),
            cut: CancellationToken::new(),
            pool: pool::Pool::new(self.limits.clone()),
            random: SystemRandom::new(),
        });
        let draining = CancellationToken::new();
        let front = match front {
            Listen::Port(address) => {
                let listener = match reserved {
                    Some(listener) => listener,
                    None => TcpListener::bind(address).await?,
                };
                let bound = listener.local_addr()?;
                ctx.tasks
                    .spawn(accept_ports(Arc::clone(&ctx), listener, draining.clone()));
                Listen::Port(bound)
            }
            #[cfg(unix)]
            Listen::Socket(path) => {
                let listener = socket::bind(&path)?;
                ctx.tasks
                    .spawn(accept_socket(Arc::clone(&ctx), listener, draining.clone()));
                Listen::Socket(path)
            }
        };
        let services = services
            .map(|(listener, home)| services::serve(&ctx, listener, home, &draining))
            .transpose()?;
        let timer = tokio::spawn(minutes(Arc::clone(&ctx)));
        Ok(Running {
            context: Arc::downgrade(&ctx),
            front,
            services,
            limits: self.limits,
            tasks: ctx.tasks.clone(),
            draining,
            cut: ctx.cut.clone(),
            pool: Arc::clone(&ctx.pool),
            timer,
        })
    }
}

impl Running {
    /// Ends: no new connection; idle ones close; the requests under way finish; what stays open (streams,
    /// `WebSockets`) may go on until [`Limits::drain`] and is then cut (decision 11).
    pub async fn drain(self) -> Drained {
        self.draining.cancel();
        self.pool.close();
        self.tasks.close();
        let clean = tokio::time::timeout(self.limits.drain, self.tasks.wait())
            .await
            .is_ok();
        if !clean {
            self.cut.cancel();
            self.tasks.wait().await;
        }
        self.timer.abort();
        Drained { clean }
    }

    /// Ends everything that is open at once, as the end of the drain does.
    pub fn cut(&self) {
        self.draining.cancel();
        self.pool.close();
        self.cut.cancel();
    }
}

/// The core's minute (S2 section 5, step 7), the sweep of what has ended in the store, and the daily copy.
async fn minutes(ctx: Arc<Ctx>) {
    let mut every = tokio::time::interval(ctx.limits.timer);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every.tick().await;
    loop {
        tokio::select! {
            () = ctx.cut.cancelled() => return,
            _ = every.tick() => {}
        }
        let now = (ctx.clock)();
        match ctx
            .shell
            .event(Event::Timer, now, &mut crate::shell::Nothing)
            .await
        {
            Ok(Decision::Rest) => {}
            Ok(decision) => tracing::info!(?decision, "the minute"),
            Err(error) => tracing::warn!(%error, "the minute had no decision"),
        }
        match ctx.shell.sweep(now).await {
            Ok(0) => {}
            Ok(swept) => tracing::debug!(swept, "what has ended is out of the store"),
            Err(error) => tracing::warn!(%error, "no sweep this minute"),
        }
        if let Some(folder) = &ctx.copies {
            let limits = &ctx.limits;
            let copy = copies::when_due(
                &ctx.shell,
                folder,
                now,
                limits.copy_every,
                limits.copies_kept,
            );
            match tokio::time::timeout(limits.copy_time, copy).await {
                Ok(Ok(None)) => {}
                Ok(Ok(Some(path))) => tracing::info!(path = %path.display(), "the store is copied"),
                Ok(Err(error)) => tracing::warn!(%error, "no copy of the store; again next minute"),
                Err(_) => tracing::warn!("the copy of the store took too long; again next minute"),
            }
        }
    }
}

async fn accept_ports(ctx: Arc<Ctx>, listener: TcpListener, draining: CancellationToken) {
    let room = Arc::new(Semaphore::new(ctx.limits.connections));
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
                if let Err(error) = stream.set_nodelay(true) {
                    tracing::debug!(%error, "no TCP_NODELAY");
                }
                let peer = Peer::Address(address.ip().to_string());
                let ctx2 = Arc::clone(&ctx);
                ctx.tasks
                    .spawn(connection(ctx2, stream, peer, draining.clone(), place));
            }
            Err(error) => {
                tracing::warn!(%error, "a connection was not taken");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

#[cfg(unix)]
async fn accept_socket(
    ctx: Arc<Ctx>,
    listener: tokio::net::UnixListener,
    draining: CancellationToken,
) {
    let room = Arc::new(Semaphore::new(ctx.limits.connections));
    loop {
        let Ok(place) = Arc::clone(&room).acquire_owned().await else {
            return;
        };
        let accepted = tokio::select! {
            () = draining.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, _)) => {
                let ctx2 = Arc::clone(&ctx);
                ctx.tasks.spawn(connection(
                    ctx2,
                    stream,
                    Peer::LocalSocket,
                    draining.clone(),
                    place,
                ));
            }
            Err(error) => {
                tracing::warn!(%error, "a connection was not taken");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// One connection of the entry in front: HTTP/1.1 with its limits, until it closes, the drain closes it
/// after its request, or the end of the drain cuts it.
async fn connection<T>(
    ctx: Arc<Ctx>,
    stream: T,
    peer: Peer,
    draining: CancellationToken,
    _place: tokio::sync::OwnedSemaphorePermit,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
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
            async move { Ok::<_, Infallible>(handle(&ctx, peer, request).await) }
        })
    };
    let served = builder
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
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
        tracing::debug!(%error, "a connection ended");
    }
}

/// One request: read strictly, decided by the core, carried out.
async fn handle(ctx: &Arc<Ctx>, peer: Peer, request: Request<Incoming>) -> Response<Out> {
    let (parts, body) = request.into_parts();
    let head = match head::read(&parts, peer) {
        Ok(head) => head,
        Err(why) => {
            tracing::debug!(?why, "a head that is not read");
            let mut refused = reply(unanswered(Unanswered::Head, &ctx.request_id(), None));
            refused.headers_mut().insert(
                header::CONNECTION,
                header::HeaderValue::from_static("close"),
            );
            return refused;
        }
    };
    if let Some(proof) = ctx.shell.local_proof(&head) {
        let body = Full::new(Bytes::from(proof))
            .map_err(Into::into)
            .boxed_unsync();
        let mut response = Response::new(body);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        return response;
    }
    if let Some(panel) = ctx.worker.as_ref().and_then(|w| w.switcher.as_ref())
        && let Some(reply) = panel.handle(&ctx.shell, &head).await
    {
        return reply;
    }
    let mut parts = Request::from_parts(parts, ());
    let upgrade = hyper::upgrade::on(&mut parts);
    let mut caller = Caller(Some(body));
    let decided = ctx
        .shell
        .event(Event::Request(head.clone()), (ctx.clock)(), &mut caller);
    match decided.await {
        Ok(Decision::Answer(answer)) => reply(answer),
        Ok(Decision::Forward(forward)) => match &ctx.local {
            Some(site) => site.respond(&ctx.shell, &forward),
            None => app::forward(ctx, forward, caller.0, None).await,
        },
        Ok(Decision::Upgrade(_)) if ctx.local.is_some() => {
            reply(unanswered(Unanswered::Head, &ctx.request_id(), None))
        }
        Ok(Decision::Upgrade(forward)) => app::forward(ctx, forward, caller.0, Some(upgrade)).await,
        Ok(other) => {
            tracing::error!(?other, "the core answered a request with this");
            away(ctx, &head)
        }
        Err(error) => {
            tracing::warn!(%error, "a request without a decision");
            away(ctx, &head)
        }
    }
}

/// The answer when no decision could be had (S2 section 6, `gateway_unavailable`).
fn away(ctx: &Ctx, head: &Head) -> Response<Out> {
    reply(unanswered(Unanswered::Away, &ctx.request_id(), Some(head)))
}

impl Ctx {
    /// A name for an answer that the core did not make.
    fn request_id(&self) -> String {
        let mut random = [0_u8; 12];
        if self.random.fill(&mut random).is_err() {
            return "req_unnamed".to_owned();
        }
        let mut name = String::from("req_");
        for byte in random {
            let _ = write!(name, "{byte:02x}");
        }
        name
    }
}

/// An answer of the gateway itself.
pub(crate) fn reply(reply: Reply) -> Response<Out> {
    let mut answer = Response::builder().status(reply.status);
    for (name, value) in &reply.fields {
        if let Some((name, value)) = app::field(name, value) {
            answer = answer.header(name, value);
        }
    }
    let body = Full::new(Bytes::from(reply.body))
        .map_err(Into::into)
        .boxed_unsync();
    answer.body(body).unwrap_or_else(|_| {
        let mut failed = Response::new(Full::default().map_err(Into::into).boxed_unsync());
        *failed.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        failed
    })
}

/// What only the caller has: the body, for a page of the gateway itself (decision 3). Policy documents do
/// not come this way.
struct Caller(Option<Incoming>);

impl Outside for Caller {
    fn body(&mut self, limit: usize) -> impl Future<Output = Option<Vec<u8>>> + Send {
        let body = self.0.take();
        async move {
            let mut body = body?;
            if body.size_hint().lower() > u64::try_from(limit).unwrap_or(u64::MAX) {
                return None;
            }
            let mut bytes = Vec::new();
            while let Some(frame) = body.frame().await {
                let frame = frame.ok()?;
                if let Some(data) = frame.data_ref() {
                    if bytes.len().saturating_add(data.len()) > limit {
                        return None;
                    }
                    bytes.extend_from_slice(data);
                }
            }
            Some(bytes)
        }
    }

    fn parts(&mut self, _digests: &[String]) -> impl Future<Output = Vec<Part>> + Send {
        std::future::ready(Vec::new())
    }
}
