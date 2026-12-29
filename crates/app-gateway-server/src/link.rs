//! The link to the control plane (spec 088 decision 35, plan section 3): the gateway asks One for its policy
//! with a held request, fetches the parts that the core asks for, and reports back every minute and after a
//! change (S2 section 5, rule 7). Every request is signed with the gateway's control key over its gateway, key,
//! audience, method, target with the query, time, nonce and body (L1, L2); the private half of that key never
//! leaves this program (L3).
//!
//! An answer that cannot be read changes nothing: the policy in force stays, and the next report counts it.
//!
//! On a node the gateway is on no network (decision 8), so `--link` is a local socket that the agent carries on
//! to One. Over a port the link speaks plain HTTP, so only to this computer: reports and changes must not cross
//! a network in clear. Remote control planes require HTTPS support.

use std::fmt;
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use ever_one_app_gateway_core::{
    Bytes as Kept, Decision, Event, LINK_FIELD, LINK_HOLD_MARGIN_S, LINK_PATH, LINK_WAIT_S,
    LinkField, LinkRequest, Millis, NONCE_BYTES, Offer, PROTOCOLS, Part, link_body, link_nonce,
};
use ever_one_crypto::es256::Es256Signer;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::http::{Request, header};
use hyper_util::rt::TokioIo;
use ring::rand::{SecureRandom as _, SystemRandom};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::serve::{Clock, Ctx, Running, app};
use crate::shell::{Outside, Shell};
use crate::store::StoreError;
use crate::vault::VaultError;
use ever_one_app_gateway_core::probe::Proof;

mod changes;

/// How long the store keeps a report: a control plane that cannot be reached from outside fetches them
/// (S2 section 5, rule 7).
pub const REPORTS_KEPT: Millis = 86_400_000;
/// How often the gateway reports when nothing changed (S2 section 5, rule 7).
pub const REPORT_EVERY: Duration = Duration::from_secs(60);
/// What the gateway waits beyond One's hold ([`ever_one_app_gateway_core::LINK_HOLD_S`]) for a held
/// answer: the way there and back (the core's [`LINK_HOLD_MARGIN_S`]).
pub const HOLD_MARGIN: Duration = Duration::from_secs(LINK_HOLD_MARGIN_S);
/// How long the gateway waits for the answer to a question for a newer policy: One's hold and the margin
/// (the core's [`LINK_WAIT_S`]). One number on both sides, so a quiet minute is an answer, never a question
/// without one.
pub const HELD_MOST: Duration = Duration::from_secs(LINK_WAIT_S);
/// How long any other answer may take. Chosen: a part is at most 1 MiB, which a slow line carries in seconds.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(30);
/// The most parts of one document (S2 section 5).
pub const PARTS_MOST: usize = 64;
/// The most bytes of one part (S2 section 5).
pub const PART_MOST: usize = 1024 * 1024;
/// The most bytes of the answer with a head and its signatures. Chosen: a head names at most 64 digests,
/// some 5 KiB; this is ten times that.
pub const OFFER_MOST: usize = 64 * 1024;
/// The first wait after a failure; it doubles up to [`WAIT_MOST`].
pub const WAIT_FIRST: Duration = Duration::from_secs(1);
/// The longest wait after failures.
pub const WAIT_MOST: Duration = Duration::from_secs(60);
/// The least time between two questions for the policy, so that a control plane that answers at once
/// without holding is not asked in a tight loop.
pub const ASK_LEAST: Duration = Duration::from_secs(1);

/// The gateway's control key (decision 27, L3). Its private part is sealed, and is not shown by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct ControlKey {
    /// Its thumbprint (RFC 7638), which names it in every signed request.
    pub id: String,
    /// The public point, as in a JWK.
    pub x: String,
    /// The other half.
    pub y: String,
    /// The private part, sealed by the vault at `control/<id>`.
    sealed: Vec<u8>,
    /// When it was made.
    pub since: Millis,
}

impl fmt::Debug for ControlKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ControlKey")
            .field("id", &self.id)
            .field("since", &self.since)
            .finish_non_exhaustive()
    }
}

impl ControlKey {
    pub(crate) const fn new(
        id: String,
        x: String,
        y: String,
        sealed: Vec<u8>,
        since: Millis,
    ) -> Self {
        Self {
            id,
            x,
            y,
            sealed,
            since,
        }
    }

    pub(crate) fn sealed(&self) -> &[u8] {
        &self.sealed
    }

    /// The public half as a JWK, which the installation gives One (decision 27).
    #[must_use]
    pub fn jwk(&self) -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": self.x,
            "y": self.y,
            "kid": self.id,
            "use": "sig",
            "alg": "ES256",
        })
    }
}

/// Why the link could not do something. It never holds a key, a body or an answer.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// The control plane cannot be reached.
    #[error("the control plane cannot be reached: {0}")]
    Unreached(std::io::ErrorKind),
    /// What came back is no HTTP that can be read.
    #[error("the control plane's answer is no HTTP: {0}")]
    Http(String),
    /// No answer in time.
    #[error("the control plane did not answer in time")]
    Slow,
    /// The answer was longer than its limit.
    #[error("the control plane's answer is too long")]
    TooLong,
    /// This computer gives no random numbers.
    #[error("this computer gives no random numbers")]
    Random,
    /// A value of the request would make the signed text ambiguous (L1).
    #[error("a value of the request cannot be signed")]
    Unsigned,
    /// A signed marker contradicts this store or a record cannot be sent safely.
    #[error("local change history needs reconciliation")]
    History,
    /// The store did not do it.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The key cannot be made or opened.
    #[error(transparent)]
    Vault(#[from] VaultError),
}

/// Where the control plane is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTo {
    /// An address and port, plain HTTP.
    Port(SocketAddr),
    /// A local socket, which the agent of a node carries on to One.
    #[cfg(unix)]
    Socket(PathBuf),
}

/// Why `--link` names no way to the control plane.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkToError {
    /// Neither form.
    #[error("a link is `port:<address>:<port>` or `socket:<path>`, not {0}")]
    Form(String),
    /// A port on another computer: the link over a port is plain HTTP.
    #[error(
        "a link over a port is plain HTTP, so it goes to this computer only, and {0} is not a loopback \
         address. Use a local listener for this link."
    )]
    NotLoopback(SocketAddr),
}

impl LinkTo {
    /// Reads `port:<address>:<port>`, a loopback address only, or `socket:<path>`.
    ///
    /// # Errors
    /// [`LinkToError`]: neither form, or a port on another computer.
    pub fn read(text: &str) -> Result<Self, LinkToError> {
        let form = || LinkToError::Form(text.to_owned());
        if let Some(address) = text.strip_prefix("port:") {
            let address: SocketAddr = address.parse().map_err(|_| form())?;
            if !address.ip().is_loopback() {
                return Err(LinkToError::NotLoopback(address));
            }
            return Ok(Self::Port(address));
        }
        #[cfg(unix)]
        if let Some(path) = text.strip_prefix("socket:")
            && !path.is_empty()
        {
            return Ok(Self::Socket(PathBuf::from(path)));
        }
        Err(form())
    }
}

/// The target of a part, when `digest` has the form of the documents (`sha256:` and 64 small hexadecimal
/// digits); a digest of any other form never shapes a request. The core checks the bytes against it again.
#[must_use]
pub fn part_target(digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:")?;
    let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    (hex.len() == 64 && hex.bytes().all(digit)).then(|| format!("{LINK_PATH}parts/{digest}"))
}

/// What the link needs to know besides the gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSettings {
    /// Where One is reached.
    pub to: LinkTo,
    /// One's origin as the gateway was installed with it, such as `https://one.example.com` (L1). Its host is
    /// the `Host` of every request.
    pub audience: String,
    /// The digest of this program's image, when the one who started it said it (the report names it).
    pub digest: Option<String>,
    /// How often to report when nothing changed: [`REPORT_EVERY`]; a test gives a shorter one.
    pub report_every: Duration,
}

impl LinkSettings {
    /// The audience as the gateway signs it, and its host, the `Host` of every request: `https://` or
    /// `http://` and a host with no path, query or user, written as One and a node's agent write an
    /// origin (the host in small letters, a default port left out), so that both sides sign the same
    /// text however the gateway was installed (L1).
    #[must_use]
    pub fn origin(&self) -> Option<(String, String)> {
        let (scheme, host) = self.audience.split_once("://")?;
        let default = match scheme {
            "https" => ":443",
            "http" => ":80",
            _ => return None,
        };
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']');
        if host.is_empty() || !host.chars().all(plain) {
            return None;
        }
        let host = host.to_ascii_lowercase();
        let host = host
            .strip_suffix(default)
            .map_or_else(|| host.clone(), str::to_owned);
        Some((format!("{scheme}://{host}"), host))
    }
}

/// What went wrong with the link since the last report.
#[derive(Debug, Default)]
struct Counts {
    /// Answers that came and could not be read: they changed nothing.
    unreadable: AtomicU64,
    /// Answers with a status that was not asked for.
    refused: AtomicU64,
    /// Questions without an answer.
    unreached: AtomicU64,
}

/// The counts that one report carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Taken {
    unreadable: u64,
    refused: u64,
    unreached: u64,
}

impl Taken {
    fn json(self) -> Value {
        json!({
            "unreadable": self.unreadable,
            "refused": self.refused,
            "unreached": self.unreached,
        })
    }
}

impl Counts {
    fn take(&self) -> Taken {
        let take = |count: &AtomicU64| count.swap(0, Ordering::Relaxed);
        Taken {
            unreadable: take(&self.unreadable),
            refused: take(&self.refused),
            unreached: take(&self.unreached),
        }
    }

    /// Gives back what a report took that the store did not keep, so the next report has it.
    fn give_back(&self, taken: Taken) {
        self.unreadable
            .fetch_add(taken.unreadable, Ordering::Relaxed);
        self.refused.fetch_add(taken.refused, Ordering::Relaxed);
        self.unreached.fetch_add(taken.unreached, Ordering::Relaxed);
    }

    fn one(count: &AtomicU64) {
        count.fetch_add(1, Ordering::Relaxed);
    }
}

/// The link of one copy of the program.
pub struct Link {
    context: Option<std::sync::Weak<Ctx>>,
    shell: Arc<Shell>,
    gateway: String,
    settings: LinkSettings,
    /// [`LinkSettings::origin`]: the audience as it is signed, and its host.
    audience: String,
    host: String,
    key: ControlKey,
    signer: Es256Signer,
    clock: Clock,
    random: SystemRandom,
    counts: Counts,
    changed: Notify,
    /// Only action names and change markers, for the observational report.
    recent_changes: std::sync::Mutex<Vec<Value>>,
}

/// One special answer to the held policy question. Never log the order.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Ordered {
    probe: String,
}

impl fmt::Debug for Link {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Link")
            .field("gateway", &self.gateway)
            .field("settings", &self.settings)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// The answer of the control plane: its status and its body.
type Answer = (u16, Vec<u8>);

impl Link {
    /// The link of this gateway, with its control key: the one in the store, or a new one ([`Shell::control`]).
    ///
    /// # Errors
    /// [`LinkError::Unsigned`]: the audience is no origin. Else as [`Shell::control`].
    pub async fn new(
        shell: Arc<Shell>,
        gateway: String,
        settings: LinkSettings,
        clock: Clock,
    ) -> Result<Self, LinkError> {
        let (audience, host) = settings.origin().ok_or(LinkError::Unsigned)?;
        let (key, signer) = shell.control(clock()).await?;
        Ok(Self {
            context: None,
            shell,
            gateway,
            settings,
            audience,
            host,
            key,
            signer,
            clock,
            random: SystemRandom::new(),
            counts: Counts::default(),
            changed: Notify::new(),
            recent_changes: std::sync::Mutex::default(),
        })
    }

    /// Enable signed checks through the serving gateway's own app transport.
    /// A different or stopped gateway cannot be used to carry a check.
    #[must_use]
    pub fn with_probes(mut self, running: &Running) -> Self {
        self.context = Some(running.context.clone());
        self
    }

    /// The control key, whose public half the installation gives One.
    #[must_use]
    pub const fn key(&self) -> &ControlKey {
        &self.key
    }

    /// Asks for the policy and reports, until `stop`.
    pub async fn run(self, stop: CancellationToken) {
        tokio::select! {
            () = stop.cancelled_owned() => {}
            () = policies(&self) => {}
            () = reports(&self) => {}
            () = changes::send(&self) => {}
        }
    }

    /// One signed request, and its answer of at most `most` bytes.
    async fn ask(
        &self,
        method: &'static str,
        target: &str,
        body: Vec<u8>,
        most: usize,
        within: Duration,
    ) -> Result<Answer, LinkError> {
        let mut nonce = [0_u8; NONCE_BYTES];
        self.random
            .fill(&mut nonce)
            .map_err(|_| LinkError::Random)?;
        let nonce = link_nonce(&nonce);
        let time = (self.clock)() / 1000;
        let hash = link_body(&body);
        let signed = LinkRequest {
            gateway: &self.gateway,
            key: &self.key.id,
            audience: &self.audience,
            method,
            target,
            time,
            nonce: &nonce,
            body: &hash,
        };
        let text = signed.text().ok_or(LinkError::Unsigned)?;
        let signature = self
            .signer
            .sign(text.as_bytes())
            .map_err(|_| LinkError::Unsigned)?;
        let field = LinkField {
            gateway: self.gateway.clone(),
            key: self.key.id.clone(),
            time,
            nonce,
            body: hash,
            signature: signature.to_vec(),
        };
        let mut request = Request::builder()
            .method(method)
            .uri(target)
            .header(header::HOST, &self.host)
            .header(LINK_FIELD, field.value());
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| LinkError::Unsigned)?;
        let sent = tokio::time::timeout(within, self.send(request, most)).await;
        let answer = sent.unwrap_or(Err(LinkError::Slow));
        if matches!(
            answer,
            Err(LinkError::Unreached(_) | LinkError::Slow | LinkError::Http(_))
        ) {
            Counts::one(&self.counts.unreached);
        }
        answer
    }

    async fn send(&self, request: Request<Full<Bytes>>, most: usize) -> Result<Answer, LinkError> {
        let unreached = |error: std::io::Error| LinkError::Unreached(error.kind());
        match &self.settings.to {
            LinkTo::Port(address) => {
                let stream = tokio::net::TcpStream::connect(address).await;
                exchange(TokioIo::new(stream.map_err(unreached)?), request, most).await
            }
            #[cfg(unix)]
            LinkTo::Socket(path) => {
                let stream = tokio::net::UnixStream::connect(path).await;
                exchange(TokioIo::new(stream.map_err(unreached)?), request, most).await
            }
        }
    }

    /// One question for a newer policy, held by One; the core takes or refuses what comes. Says whether to
    /// wait before the next one.
    async fn ask_policy(&self) -> Result<Asked, LinkError> {
        let after = self.shell.policy_version().await?.unwrap_or(0);
        let target = format!("{LINK_PATH}policy?after={after}");
        let (status, body) = self
            .ask("GET", &target, Vec::new(), OFFER_MOST, HELD_MOST)
            .await?;
        match status {
            200 => {}
            // Nothing newer while One held the question.
            204 => return Ok(Asked::Again),
            status => {
                Counts::one(&self.counts.refused);
                tracing::warn!(status, "the control plane does not give the policy");
                return Ok(Asked::Wait);
            }
        }
        if let Ok(order) = serde_json::from_slice::<Ordered>(&body) {
            if let Some(ctx) = self.context.as_ref().and_then(std::sync::Weak::upgrade)
                && Arc::ptr_eq(&ctx.shell, &self.shell)
                && let Some(program) = &self.settings.digest
            {
                let receipt = app::execute(&ctx, order.probe, program).await;
                self.prove(Proof {
                    gateway: self.gateway.clone(),
                    program: program.clone(),
                    policy: after,
                    receipt,
                })
                .await?;
            } else {
                Counts::one(&self.counts.refused);
            }
            return Ok(Asked::Again);
        }
        let Ok(offer) = serde_json::from_slice::<Offer>(&body) else {
            Counts::one(&self.counts.unreadable);
            tracing::warn!("the control plane's policy cannot be read; the one in force stays");
            return Ok(Asked::Wait);
        };
        let now = (self.clock)();
        let decision = self
            .shell
            .event(Event::Policy(offer), now, &mut Fetch(self))
            .await;
        match decision {
            Ok(Decision::PolicyTaken { version, .. }) => {
                tracing::info!(version, "a policy is in force");
                self.changed.notify_one();
                Ok(Asked::Again)
            }
            Ok(Decision::PolicyRefused { reason, .. }) => {
                tracing::warn!(%reason, "a policy is refused; the one in force stays");
                self.changed.notify_one();
                Ok(Asked::Wait)
            }
            Ok(Decision::PolicyUnreadable { reason, .. }) => {
                Counts::one(&self.counts.unreadable);
                tracing::warn!(reason, "a policy cannot be read; the one in force stays");
                self.changed.notify_one();
                Ok(Asked::Wait)
            }
            Ok(decision) => {
                tracing::warn!(?decision, "a policy was not decided; it can come again");
                Ok(Asked::Wait)
            }
            Err(error) => {
                tracing::warn!(%error, "a policy was not decided; it can come again");
                Ok(Asked::Wait)
            }
        }
    }

    /// Proofs never enter the report store or use its replay path. The
    /// control plane must consume the exact pending order on this request.
    async fn prove(&self, proof: Proof) -> Result<(), LinkError> {
        if !proof.valid_for(&self.gateway)
            || self.shell.policy_version().await?.unwrap_or(0) != proof.policy
        {
            return Err(LinkError::Unsigned);
        }
        let body = serde_json::to_vec(&proof).map_err(|_| LinkError::Unsigned)?;
        let (status, _) = self
            .ask(
                "POST",
                &format!("{LINK_PATH}probe"),
                body,
                1024,
                ANSWER_WITHIN,
            )
            .await?;
        if status != 204 {
            Counts::one(&self.counts.refused);
            return Err(LinkError::Http(format!("probe receipt answered {status}")));
        }
        Ok(())
    }

    /// One report (S2 section 5, rule 7): numbered and kept by the store, then sent.
    ///
    /// A report may lag the newest policy decision by one report: `policy.refused` is read from the
    /// store, `policy.last` from the shell's note, and a report the timer sends between the two can
    /// carry the count with `last: null`. The report the decision wakes carries both; One takes the
    /// lagging one as it is, never as an error.
    async fn report(&self) -> Result<u64, LinkError> {
        let now = (self.clock)();
        let stored = self.shell.policy_version().await?;
        let last = self.shell.last_policy();
        let refused = self.shell.refusals().await?;
        let changes = self
            .recent_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let taken = self.counts.take();
        let link = taken.json();
        let make = |number: u64| {
            let report = json!({
                "gateway": self.gateway,
                "number": number,
                "at": now,
                "protocols": { "from": PROTOCOLS.start(), "to": PROTOCOLS.end() },
                "program": {
                    "version": env!("CARGO_PKG_VERSION"),
                    "digest": self.settings.digest,
                },
                "policy": { "stored": stored, "last": last, "refused": refused },
                "link": link,
                "changes": changes,
                "measures": [],
            });
            report.to_string()
        };
        // Once the store has it, a report keeps its counts for a day even when it is not sent: the control
        // plane can fetch it (rule 7). Only one that the store did not keep gives them back.
        let kept = self.shell.report(now, &make).await;
        let (number, body) = kept.inspect_err(|_| self.counts.give_back(taken))?;
        let target = format!("{LINK_PATH}report");
        let (status, _) = self
            .ask(
                "POST",
                &target,
                body.into_bytes(),
                OFFER_MOST,
                ANSWER_WITHIN,
            )
            .await?;
        if matches!(status, 200 | 202 | 204) {
            Ok(number)
        } else {
            Counts::one(&self.counts.refused);
            Err(LinkError::Http(format!("the report is answered {status}")))
        }
    }
}

/// What the next question for the policy waits for.
enum Asked {
    /// Nothing: ask again (after [`ASK_LEAST`]).
    Again,
    /// The next wait of the backoff.
    Wait,
}

/// One request on a connection of its own, and its answer.
async fn exchange<T>(io: T, request: Request<Full<Bytes>>, most: usize) -> Result<Answer, LinkError>
where
    T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let http = |error: hyper::Error| LinkError::Http(error.to_string());
    let (mut send, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(http)?;
    let driven = tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::debug!(%error, "the connection to the control plane ended");
        }
    });
    let answer = send.send_request(request).await.map_err(http);
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            driven.abort();
            return Err(error);
        }
    };
    let status = answer.status().as_u16();
    let body = Limited::new(answer.into_body(), most).collect().await;
    driven.abort();
    let body = body.map_err(|_| LinkError::TooLong)?.to_bytes();
    Ok((status, body.to_vec()))
}

/// The parts that the core asks for, from the control plane.
struct Fetch<'a>(&'a Link);

impl Outside for Fetch<'_> {
    fn body(&mut self, _limit: usize) -> impl Future<Output = Option<Vec<u8>>> + Send {
        std::future::ready(Some(Vec::new()))
    }

    fn parts(&mut self, digests: &[String]) -> impl Future<Output = Vec<Part>> + Send {
        let link = self.0;
        let digests: Vec<String> = digests.iter().take(PARTS_MOST).cloned().collect();
        async move {
            let mut parts = Vec::with_capacity(digests.len());
            for digest in digests {
                let Some(target) = part_target(&digest) else {
                    Counts::one(&link.counts.unreadable);
                    tracing::warn!(
                        "an offer names a part in a form that is not a digest; it is not asked for"
                    );
                    continue;
                };
                let got = link
                    .ask("GET", &target, Vec::new(), PART_MOST, ANSWER_WITHIN)
                    .await;
                match got {
                    Ok((200, bytes)) => parts.push(Part {
                        digest,
                        bytes: Kept(bytes),
                    }),
                    Ok((status, _)) => {
                        Counts::one(&link.counts.refused);
                        tracing::warn!(status, "a part of the policy is not given");
                    }
                    Err(error) => tracing::warn!(%error, "a part of the policy did not come"),
                }
            }
            parts
        }
    }
}

/// The waits after failures: from [`WAIT_FIRST`], doubling up to [`WAIT_MOST`], each a fifth shorter or
/// longer at random, so that many gateways that lost One at once do not come back at once.
struct Backoff {
    next: Duration,
    random: SystemRandom,
}

impl Backoff {
    fn new() -> Self {
        Self {
            next: WAIT_FIRST,
            random: SystemRandom::new(),
        }
    }

    const fn reset(&mut self) {
        self.next = WAIT_FIRST;
    }

    fn wait(&mut self) -> Duration {
        let this = self.next;
        self.next = self.next.saturating_mul(2).min(WAIT_MOST);
        let mut byte = [0_u8; 1];
        let spread = if self.random.fill(&mut byte).is_ok() {
            let [byte] = byte;
            0.8 + 0.4 * f64::from(byte) / 255.0
        } else {
            1.0
        };
        this.mul_f64(spread)
    }
}

async fn policies(link: &Link) {
    let mut backoff = Backoff::new();
    loop {
        let began = tokio::time::Instant::now();
        let wait = match link.ask_policy().await {
            Ok(Asked::Again) => {
                backoff.reset();
                ASK_LEAST.saturating_sub(began.elapsed())
            }
            Ok(Asked::Wait) => backoff.wait(),
            Err(error) => {
                tracing::warn!(%error, "no policy from the control plane this time");
                backoff.wait()
            }
        };
        tokio::time::sleep(wait).await;
    }
}

async fn reports(link: &Link) {
    let mut every = tokio::time::interval(link.settings.report_every);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            () = link.changed.notified() => {}
        }
        match link.report().await {
            Ok(number) => tracing::debug!(number, "reported"),
            Err(error) => tracing::warn!(
                %error,
                "no report reached the control plane this time; one the store numbered stays there for a day"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;
    use crate::vault::Vault;
    use ever_one_app_gateway_core::LINK_HOLD_S;

    fn vault() -> Vault {
        let line = format!("k1 {}\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
        Vault::read("gtw_1", &line).expect("a file of keys")
    }

    /// L3: the private part shows nowhere, neither in `Debug` nor in what leaves the gateway.
    #[test]
    fn the_control_key_shows_no_private_part() {
        let vault = vault();
        let key = vault.make_control_key(1).expect("a key");
        let sealed = String::from_utf8(key.sealed().to_vec()).expect("sealed values are text");
        let shown = format!("{key:?} {key:#?}");
        assert!(!shown.contains(&sealed), "{shown}");
        assert!(!shown.contains("sealed"), "{shown}");
        let jwk = key.jwk();
        assert!(jwk.get("d").is_none(), "{jwk}");
        assert!(!jwk.to_string().contains(&sealed), "{jwk}");
        // It opens, at its own place, as the key whose thumbprint is its id.
        let signer = vault.control_signer(&key).expect("it opens");
        assert_eq!(signer.public().thumbprint(), key.id);
        // The signer holds the opened key, not the sealed one: neither its PKCS#8 document nor the
        // private scalar in it shows, as bytes or as text.
        let sealed_text = std::str::from_utf8(key.sealed()).expect("sealed values are text");
        let document = vault
            .open(&crate::vault::place_of_control(&key.id), sealed_text)
            .expect("it opens");
        let shown = format!("{signer:?} {signer:#?}");
        // In the document: the version of the EC key (`02 01 01`), then the scalar's 32 bytes
        // (`04 20`).
        let at = document
            .windows(5)
            .position(|bytes| bytes == [0x02, 0x01, 0x01, 0x04, 0x20])
            .expect("the private scalar's place")
            + 5;
        let scalar = document.get(at..at + 32).expect("the private scalar");
        for secret in [&document[..], scalar] {
            let hex = secret.iter().fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
            for text in [hex, URL_SAFE_NO_PAD.encode(secret), format!("{secret:?}")] {
                assert!(!shown.contains(&text), "{shown}");
            }
        }
        assert!(!shown.contains(&sealed));

        // A key whose sealed part is known text: none of it, nor its bytes as numbers, is shown.
        let known = ControlKey::new(
            "kid".to_owned(),
            "x".to_owned(),
            "y".to_owned(),
            b"the private part".to_vec(),
            1,
        );
        let shown = format!("{known:?} {known:#?}");
        assert!(!shown.contains("private"), "{shown}");
        assert!(!shown.contains("116, 104, 101"), "{shown}");
    }

    #[test]
    fn the_waits_double_up_to_a_minute_with_a_spread() {
        let mut backoff = Backoff::new();
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60, 60] {
            let wait = backoff.wait();
            let middle = Duration::from_secs(seconds);
            assert!(wait >= middle.mul_f64(0.79), "{wait:?} for {middle:?}");
            assert!(wait <= middle.mul_f64(1.21), "{wait:?} for {middle:?}");
        }
        backoff.reset();
        assert!(backoff.wait() <= Duration::from_millis(1210));
    }

    #[test]
    fn the_audience_is_an_origin() {
        let settings = |audience: &str| LinkSettings {
            to: LinkTo::Port(SocketAddr::from(([127, 0, 0, 1], 9))),
            audience: audience.to_owned(),
            digest: None,
            report_every: REPORT_EVERY,
        };
        let origin = |audience: &str| settings(audience).origin();
        let one = |audience: &str, host: &str| Some((audience.to_owned(), host.to_owned()));
        for written in [
            "https://one.example.com",
            "https://One.Example.COM",
            "https://one.example.com:443",
        ] {
            assert_eq!(
                origin(written),
                one("https://one.example.com", "one.example.com"),
                "{written}"
            );
        }
        assert_eq!(
            origin("http://127.0.0.1:8080"),
            one("http://127.0.0.1:8080", "127.0.0.1:8080")
        );
        assert_eq!(
            origin("http://localhost:80"),
            one("http://localhost", "localhost")
        );
        for not_one in [
            "one.example.com",
            "https://",
            "https://one.example.com/v1",
            "https://one.example.com?a=1",
            "https://ada@one.example.com",
            "https://one example.com",
            "ftp://one.example.com",
        ] {
            assert_eq!(origin(not_one), None, "{not_one}");
        }
    }

    #[test]
    fn a_link_is_a_port_of_this_computer_or_a_socket() {
        for here in ["127.0.0.1:9", "[::1]:9"] {
            let port: SocketAddr = here.parse().expect("an address");
            assert_eq!(
                LinkTo::read(&format!("port:{here}")),
                Ok(LinkTo::Port(port))
            );
        }
        // The link refuses plain HTTP over a network.
        for away in [
            "10.0.0.5:443",
            "0.0.0.0:9",
            "[2001:db8::1]:443",
            "192.168.1.2:80",
        ] {
            let port: SocketAddr = away.parse().expect("an address");
            let refused = LinkTo::read(&format!("port:{away}"));
            assert_eq!(refused, Err(LinkToError::NotLoopback(port)), "{away}");
            let said = refused
                .err()
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(said.contains("loopback"), "{said}");
        }
        for not_one in [
            "port:nine",
            "port:one.example.com:443",
            "https://one.example.com",
            "socket:",
        ] {
            let refused = LinkTo::read(not_one);
            assert_eq!(
                refused,
                Err(LinkToError::Form(not_one.to_owned())),
                "{not_one}"
            );
        }
        #[cfg(unix)]
        {
            let socket = LinkTo::Socket(PathBuf::from("/run/ever/link.sock"));
            assert_eq!(LinkTo::read("socket:/run/ever/link.sock"), Ok(socket));
        }
    }

    #[test]
    fn only_a_digest_shapes_the_target_of_a_part() {
        let digest = format!("sha256:{}", "0123456789abcdef".repeat(4));
        let target = part_target(&digest);
        assert_eq!(target, Some(format!("/v1/app-gateway/link/parts/{digest}")));
        let a = |count: usize| "a".repeat(count);
        for not_one in [
            format!("sha256:{}", a(63)),
            format!("sha256:{}", a(65)),
            format!("sha256:{}", "A".repeat(64)),
            format!("sha512:{}", a(64)),
            format!("sha256:../../{}", a(58)),
            format!("sha256:{}/x", a(62)),
            format!("sha256:{}?a", a(62)),
            format!("sha256:{} b", a(62)),
            format!("sha256:{}%2f", a(61)),
            a(64),
            String::new(),
        ] {
            assert_eq!(part_target(&not_one), None, "{not_one}");
        }
    }

    /// One's hold and the gateway's limit are one number: a quiet question is answered before the gateway
    /// gives up on it, with room for the way.
    #[test]
    fn the_hold_stays_under_the_limit() {
        const {
            assert!(LINK_HOLD_S < HELD_MOST.as_secs());
            assert!(HELD_MOST.as_secs() >= LINK_HOLD_S + 10);
        }
    }

    #[test]
    fn counts_that_the_store_did_not_keep_come_back() {
        let counts = Counts::default();
        Counts::one(&counts.unreadable);
        Counts::one(&counts.unreached);
        Counts::one(&counts.unreached);
        let taken = counts.take();
        assert_eq!(counts.take(), Taken::default());
        Counts::one(&counts.refused);
        counts.give_back(taken);
        let again = counts.take();
        assert_eq!(
            again,
            Taken {
                unreadable: 1,
                refused: 1,
                unreached: 2
            }
        );
        assert_eq!(
            again.json(),
            json!({ "unreadable": 1, "refused": 1, "unreached": 2 })
        );
    }
}
