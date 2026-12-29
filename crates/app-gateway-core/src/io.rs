//! What crosses the border between the core and a shell (decision 1): events go in, needs come out and
//! are answered, a decision ends it. Nothing here does anything by itself.

use std::fmt;
use std::sync::Arc;

use ever_app_route as route;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use serde_json::{Map, Value};

use crate::document::{KeptPolicy, Offer, Part, Refusal, Refusals};
use crate::keys::{Key, KeyTable};
use crate::policy::{App, Person, Policy, Upstream};
use crate::session::{Handoff, Session};
use crate::text::{Hash, b64, unb64};

/// Milliseconds since 1970, as the shell's clock says.
pub type Millis = u64;

/// The value of a header field: bytes, because not every program sends text. It is not printed for
/// debugging, because it may be a secret.
#[derive(Clone, PartialEq, Eq)]
pub struct FieldValue(pub Vec<u8>);

impl FieldValue {
    /// The value, when it is text.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        str::from_utf8(&self.0).ok()
    }
}

impl AsRef<[u8]> for FieldValue {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl<T: Into<Vec<u8>>> From<T> for FieldValue {
    fn from(value: T) -> Self {
        Self(value.into())
    }
}

impl fmt::Debug for FieldValue {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "<{} bytes>", self.0.len())
    }
}

impl Serialize for FieldValue {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&self.0.escape_ascii())
    }
}

/// Bytes that are no text: a signature, a part of a document. In JSON they are base64url.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl fmt::Debug for Bytes {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "<{} bytes>", self.0.len())
    }
}

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&b64(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        let bytes = unb64(&text).ok_or_else(|| D::Error::custom("not base64url"))?;
        Ok(Self(bytes))
    }
}

/// Header fields in the order of the message.
pub type Fields = Vec<(String, FieldValue)>;

/// Whom the connection comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Peer {
    /// An address of the network.
    Address(String),
    /// A local socket, which only the entry in front of the gateway can open.
    LocalSocket,
}

/// The head of a request, as the shell's strict parser read it.
#[derive(Debug, Clone, Serialize)]
pub struct Head {
    /// The method, as it was written.
    pub method: String,
    /// The host that the connection names. Never from a forwarding header.
    pub host: String,
    /// The path, as it was sent.
    pub path: String,
    /// What stands after `?`.
    pub query: Option<String>,
    /// All fields except `Host`.
    pub fields: Fields,
    /// Whom the connection comes from.
    pub peer: Peer,
}

impl Head {
    /// The value of a field that stands there once and is text.
    pub(crate) fn one(&self, name: &str) -> Option<&str> {
        let mut found = self.all(name);
        match (found.next(), found.next()) {
            (Some(value), None) => value,
            _ => None,
        }
    }

    pub(crate) fn all<'a>(&'a self, name: &str) -> impl Iterator<Item = Option<&'a str>> {
        let named = move |(n, _): &&(String, FieldValue)| n.eq_ignore_ascii_case(name);
        self.fields
            .iter()
            .filter(named)
            .map(|(_, value)| value.text())
    }

    /// Whether the browser opens an address in a tab. Only then is a sign-in started (S2 section 2, step
    /// 5). A browser that says what it does is believed; an old one is judged by what it accepts.
    pub(crate) fn opens_a_page(&self) -> bool {
        self.method == "GET"
            && match (self.one("sec-fetch-mode"), self.one("sec-fetch-dest")) {
                (Some(mode), dest) => mode == "navigate" && dest.is_none_or(|d| d == "document"),
                (None, _) => self.wants_a_page(),
            }
    }

    /// Whether a person reads the answer.
    pub(crate) fn wants_a_page(&self) -> bool {
        self.one("accept")
            .is_some_and(|accept| accept.contains("text/html"))
    }

    /// Whether this asks for a WebSocket. No other protocol is ever carried on: it would be a tunnel to
    /// the app past every check of the requests inside it.
    pub(crate) fn upgrade(&self) -> bool {
        let to = self.one("upgrade").unwrap_or_default();
        self.method == "GET" && to.eq_ignore_ascii_case("websocket")
    }

    pub(crate) fn changes(&self) -> bool {
        changes(&self.method, self.upgrade())
    }
}

/// Whether a request can change something. A `websocket` carries whatever its two ends say, so it can.
fn changes(method: &str, upgrade: bool) -> bool {
    upgrade || !matches!(method, "GET" | "HEAD" | "OPTIONS")
}

/// Only one-way hashes cross into the store during node setup.
#[derive(Clone, PartialEq)]
pub struct FirstClaim {
    /// SHA-256 of the invitation fragment.
    pub offer: Hash,
    /// Ten independent recovery secrets, retained only by their recipient.
    pub recovery: [Hash; 10],
}

impl fmt::Debug for FirstClaim {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("FirstClaim").finish_non_exhaustive()
    }
}

/// What a shell tells the core.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Event {
    /// A request came.
    Request(Head),
    /// The private node's recovery page. It never accepts a control-plane credential.
    #[serde(skip)]
    Recover(Head),
    /// The local node profile's first administrator.
    #[serde(skip)]
    Claim {
        /// A strictly parsed request, before the first claim.
        head: Head,
        /// Thumbprint of the workspace key actually pinned by this gateway.
        fingerprint: String,
    },
    /// An answer or a connection is still open; may it stay? Asked at least every [`RECHECK_S`].
    StillOpen(Open),
    /// The control plane offers a policy document. Only its head: the parts are asked for when the head is
    /// good ([`Need::Parts`]).
    Policy(Offer),
    /// An order from the signed control link, never a request from a visitor.
    #[serde(skip)]
    Probe(Box<crate::probe::Order>),
    /// The start of the program, and then every minute: keys, and the policy that the store has.
    Timer,
}

/// How long an open answer or connection may go on before the shell asks again (S2 section 2, step 10).
pub const RECHECK_S: u16 = 60;

/// What the core needs to know before it can go on. There is no other way to a store or a key.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Need {
    /// One step in the store. The audit lines are written in the same step, or the step does not happen
    /// (decision 67).
    Store {
        /// The step.
        op: StoreOp,
        /// The lines for the audit list.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        audit: Vec<AuditLine>,
    },
    /// An ES256 signature over `text`, in the fixed form of 64 bytes.
    Sign {
        /// The key ([`Key::id`]).
        key: String,
        /// What is signed.
        text: String,
    },
    /// A new ES256 key, its private part sealed.
    MakeKey,
    /// Whether `signature` is one of `key` over `text` (ES256).
    Verify {
        /// A public JWK.
        key: Map<String, Value>,
        /// The signature.
        signature: Bytes,
        /// What was signed.
        text: Bytes,
    },
    /// The parts of the document that is offered, from wherever it comes.
    Parts {
        /// Their digests.
        digests: Vec<String>,
    },
    /// The body of this request, which is for a page of the gateway itself (decision 3).
    Body {
        /// The most bytes it may have.
        limit: usize,
    },
}

/// One atomic step in the store of this gateway.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StoreOp {
    /// Answered by [`Answered::Session`].
    SessionGet {
        /// The session.
        hash: Hash,
    },
    /// Consume an unexpired invitation and persist the administrator, recovery
    /// hashes, session and audit in a single transaction.
    #[serde(skip)]
    FirstClaim {
        /// The supplied hashes.
        claim: Box<FirstClaim>,
        /// The administrator's first home session.
        session: Box<Session>,
        /// Policy revision under which it is issued.
        revision: u64,
    },
    /// Is this home session held by this gateway's local administrator?
    LocalAdmin {
        /// A live home session.
        hash: Hash,
    },
    /// Count a recovery attempt for the enrolled administrator, and return
    /// the person only for an unused matching code.
    #[serde(skip)]
    RecoveryLookup {
        /// A one-way hash of the supplied code.
        hash: Hash,
        /// The attempt's timestamp.
        at: Millis,
    },
    /// Consume that code, revoke the person's previous sessions, issue the
    /// new home session and record the recovery, all in one transaction.
    #[serde(skip)]
    RecoveryUse {
        /// The same one-way hash as in the lookup.
        hash: Hash,
        /// New home session for the person established by the code.
        session: Box<Session>,
        /// Policy revision under which the person is active.
        revision: u64,
    },
    /// The latest audited local administrator recovery events, newest first.
    RecoveryNotices,
    /// Writes a session and ends the one this browser had before.
    ///
    /// The session of an app is written only while a home session with the same `sid` is there. Else the
    /// person has signed out while the code was on its way: [`Answered::Stale`], nothing is written, no
    /// audit line either.
    SessionPut {
        /// The new one.
        session: Box<Session>,
        /// The old one.
        replaces: Option<Hash>,
    },
    /// The session was used. [`Answered::Stale`] when there is no such session: it has ended, perhaps at
    /// another copy of the program, and nothing is written.
    SessionSeen {
        /// The session.
        hash: Hash,
        /// When.
        at: Millis,
        /// When it ends without further use.
        ends_at: Millis,
    },
    /// Ends sessions, of the home and of every app.
    SessionsEnd {
        /// Which.
        who: Who,
    },
    /// Writes a hand-off code.
    HandoffPut {
        /// The code's hash and what it is bound to.
        handoff: Box<Handoff>,
    },
    /// Takes a code out of the store: whoever comes second gets nothing. Answered by
    /// [`Answered::Handoff`].
    HandoffTake {
        /// The code's hash.
        hash: Hash,
    },
    /// Atomically take an order once with the policy revision used to verify it.
    ProbeUse {
        /// A purpose-separated hash of the gateway and nonce.
        hash: Hash,
        /// First time the replay record can be discarded.
        ends_at: Millis,
        /// Expected policy revision, zero before the first publication.
        revision: u64,
    },
    /// Record a refused order or the outcome of an attempted call.
    ProbeAudit,
    /// Answered by [`Answered::Keys`].
    KeysGet,
    /// Writes the whole table of keys, if its revision is still `was`; else [`Answered::Stale`].
    KeysPut {
        /// The revision that was read.
        was: u64,
        /// The new table.
        keys: Vec<Key>,
    },
    /// The policy of the store, when its revision is higher. Answered by [`Answered::Policy`].
    PolicyGet {
        /// The revision that this copy of the program knows.
        newer_than: u64,
    },
    /// Writes a policy in place of the one with the revision `was` (0: there is none); else
    /// [`Answered::Stale`]. It may not be lost or come back older: from it the gateway knows the highest
    /// version it has ever taken. Parts that the store has already, by their digest, can stay as they are.
    PolicyPut {
        /// The revision in the store.
        was: u64,
        /// The policy.
        policy: Box<KeptPolicy>,
        /// People whose sessions end in the same step.
        ends: Vec<String>,
    },
    /// A document was refused. The store keeps only the last refusal and counts: one more when the refusal
    /// before it has the same `after`, else this is the first.
    PolicyRefused {
        /// This one.
        last: Refusal,
    },
    /// Answered by [`Answered::Refusals`].
    PolicyRefusals,
}

/// Whose sessions end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Who {
    /// This one.
    One(Hash),
    /// One sign-in: the session of the home and all sessions of apps made from it.
    SignIn(String),
    /// Everything of one person.
    Person(String),
}

/// One line of the audit list (S2 section 7). Never a body, a query, a token or a cookie.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditLine {
    /// When.
    pub at: Millis,
    /// The request.
    pub request: String,
    /// The person.
    pub who: String,
    /// The app, when one is meant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// What was done.
    pub action: &'static str,
    /// The id of whom or what it is about: a person, a group, an app or a key. Never a name or an address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The change made at this gateway (`lch_…`). The list of changes does not live as long as the audit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// The person came in as `admin` without a grant, by the group `admins` (S2 section 5).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub admin_by_group: bool,
}

/// The answer to one [`Need`].
#[derive(Debug, Clone)]
pub enum Answered {
    /// The locally enrolled administrator cannot be restricted remotely.
    Protected,
    /// The administrator bound to an unused recovery code.
    Recovery(Option<String>),
    /// The account's durable recovery attempt budget was exhausted.
    RecoveryLimited,
    /// Timestamp and action only. No person, secret, link or hash.
    RecoveryNotices(Vec<(Millis, String)>),
    /// The step is done.
    Done,
    /// What the step relies on is no longer so, and nothing was written.
    Stale,
    /// The session, if there is one.
    Session(Option<Box<Session>>),
    /// What the code was bound to, if it was still there.
    Handoff(Option<Box<Handoff>>),
    /// The gateway's keys.
    Keys(KeyTable),
    /// 64 bytes.
    Signature(Vec<u8>),
    /// A new key: the two halves of its public point as in a JWK, and the sealed private part.
    Key {
        /// `x`
        x: String,
        /// `y`
        y: String,
        /// Opaque to the core.
        sealed: Vec<u8>,
    },
    /// The policy, if there is a newer one.
    Policy(Option<Box<KeptPolicy>>),
    /// The refusals, if there was one.
    Refusals(Option<Refusals>),
    /// Whether the signature is right.
    Verified(bool),
    /// The parts that could be had.
    Parts(Vec<Part>),
    /// The body; `None` when it was longer than the limit.
    Body(Option<Vec<u8>>),
    /// The store or the keys cannot be reached. Never an open door.
    Away,
}

/// What comes next.
#[derive(Debug)]
pub enum Step {
    /// Answer all of these, in this order, and go on with [`crate::Core::resume`].
    Need(Vec<Need>),
    /// This is what happens.
    Done(Box<Decision>),
}

/// The end of an event.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Decision {
    /// The gateway answers itself.
    Answer(Reply),
    /// The app answers.
    Forward(Forward),
    /// The app answers, and the connection becomes a WebSocket.
    Upgrade(Forward),
    /// What is open may go on.
    Stay,
    /// The document is in force, and the store has it.
    PolicyTaken {
        /// Its version.
        version: u64,
        /// Hosts in it that are still kept for another app (S2 section 6). Their new apps are closed until
        /// then, and the report says so.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        held: Vec<String>,
        /// How many things it opens that wait for a yes at this gateway.
        waiting: usize,
        /// It names a change of this gateway that the store does not have.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        changes_unknown: bool,
    },
    /// The document is refused as a whole, and the one before stays in force (S2 section 5).
    PolicyRefused {
        /// Why, as the report names it.
        reason: &'static str,
        /// The field that is wrong, as a JSON Pointer.
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// The timer found a document in the store that this copy of the program cannot read. The one before goes on
    /// counting here, so this is said every minute until a readable one is in force (the report of S2
    /// section 5 shows it).
    PolicyUnreadable {
        /// The version in the store.
        version: u64,
        /// The version that counts here; nothing when there is none.
        in_force: Option<u64>,
        /// Why, as the report names it.
        reason: &'static str,
        /// The field that is wrong, as a JSON Pointer.
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// What is open ends now. For a policy document: nothing was decided, it can be offered again.
    End {
        /// Why, as a code of S2 section 6.
        code: &'static str,
    },
    /// The timer has done its work.
    Rest,
}

/// An answer of the gateway itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reply {
    /// The status.
    pub status: u16,
    /// The fields.
    pub fields: Fields,
    /// The body.
    pub body: String,
}

/// A request as the app gets it.
#[derive(Debug, Serialize)]
pub struct Forward {
    /// Where the app is.
    pub to: Upstream,
    /// The value of `Host`.
    pub host: String,
    /// The path in its one normal form.
    pub path: String,
    /// The query, unchanged.
    pub query: Option<String>,
    /// All fields the app gets, and no others.
    pub fields: Fields,
    /// For [`crate::Core::answer`].
    pub rules: AnswerRules,
    /// For [`Event::StillOpen`], while the answer or the connection is open.
    pub open: Open,
}

/// What the answer of the app is judged by. It keeps the policy the request was decided with, so that
/// one request never meets two.
#[derive(Clone, Serialize)]
pub struct AnswerRules {
    #[serde(skip)]
    pub(crate) policy: Arc<dyn Policy>,
    #[serde(skip)]
    pub(crate) app: Arc<App>,
    /// When the request came.
    pub(crate) now: Millis,
    pub(crate) origin: Option<String>,
    /// The route is public.
    pub(crate) public: bool,
    /// A person reads the answer.
    pub(crate) page: bool,
    pub(crate) request: String,
}

impl fmt::Debug for AnswerRules {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "AnswerRules({}, {})", self.app.id, self.request)
    }
}

/// Who has something open, so that the right can be asked again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Open {
    /// The app's host.
    pub host: String,
    /// The app.
    pub app: String,
    /// Its environment.
    pub environment: String,
    /// The method of the request.
    pub method: String,
    /// Its path in normal form.
    pub path: String,
    /// It is a `websocket`.
    pub upgrade: bool,
    /// The origin of the page that began it, when the app lets that origin in.
    pub origin: Option<String>,
    /// The session and its person, when there is one.
    pub session: Option<(Hash, Person)>,
}

impl Open {
    pub(crate) fn changes(&self) -> bool {
        changes(&self.method, self.upgrade)
    }
}

/// What went wrong between the gateway and the app. The shell sees it, the core words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Trouble {
    /// No connection.
    Unreachable,
    /// No answer in time.
    TooSlow,
    /// The request is larger than allowed.
    TooLarge,
}

impl Peer {
    pub(crate) fn as_route(&self) -> route::Peer<'_> {
        match self {
            Self::Address(address) => route::Peer::Address(address),
            Self::LocalSocket => route::Peer::LocalSocket,
        }
    }
}
