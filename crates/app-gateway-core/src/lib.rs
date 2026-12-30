//! Every decision of the app gateway (spec 088), and nothing else.
//!
//! The core is a state machine (decision 1). It has no clock, no random source, no async and no socket: a
//! shell gives it an [`Event`] with the time and 64 random bytes, and gets back what the core [`Need`]s to
//! know, or the [`Decision`]. The server form and the worker form are two shells around this one crate,
//! so a request is judged the same on every target.
//!
//! ```text
//! let (mut flow, mut step) = core.start(event, now, random);
//! let decision = loop {
//!     match step {
//!         Step::Done(decision) => break decision,
//!         Step::Need(needs) => step = core.resume(&mut flow, answer_all(needs)),
//!     }
//! };
//! ```
//!
//! | Part | Content |
//! |---|---|
//! | [`request`] | the life of a request to an app, S2 section 2 |
//! | [`own`] | the gateway's own addresses and the one check in front of them |
//! | [`session`] | sessions, the way from the home to an app, sign-out |
//! | [`identity`], [`keys`] | the token an app gets, and the keys that sign it |
//! | [`document`] | how a policy document is taken, kept and read again |
//! | [`policy`] | what the core asks of the policy in force |
//! | [`link`] | what a request of the gateway to its control plane signs (plan section 3, L1 and L2) |
//!
//! The rules for hosts, paths, header fields, cookies and origins are in `ever-app-route`, those for the
//! document and for rights in `ever-app-policy`. Other products use both too. What is here may not crash: one crash answers 500 to every request a copy works on
//! (decision 95). Therefore the lints below.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::arithmetic_side_effects
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )
)]

mod claim;
mod document;
mod floods;
mod flow;
mod identity;
mod io;
mod keys;
mod link;
mod local;
mod own;
mod pages;
mod policy;
mod preview;
pub mod probe;
mod recovery;
mod request;
mod session;
#[cfg(test)]
mod testing;
mod text;

use std::collections::HashMap;
use std::sync::Arc;

pub use claim::claim_link;
pub use document::{KeptPolicy, Offer, Part, Pin, Reach, Refusal, Refusals};
pub use flow::Flow;
pub use io::{
    AnswerRules, Answered, AuditLine, Bytes, Decision, Event, FieldValue, Fields, FirstClaim,
    Forward, Head, Millis, Need, Open, Peer, RECHECK_S, Reply, Step, StoreOp, Trouble, Who,
};
pub use keys::{Key, KeyState, KeyTable};
pub use link::{
    LINK_AHEAD_S, LINK_FIELD, LINK_FORM, LINK_HOLD_MARGIN_S, LINK_HOLD_S, LINK_NONCES_KEPT_S,
    LINK_PATH, LINK_VALID_S, LINK_WAIT_S, LinkField, LinkRequest, NONCE_BYTES, PROTOCOLS,
    link_body, link_fresh, link_nonce,
};
pub use local::{Change, Former, Intervention, Local, Opening};
pub use own::local_actions;
pub use pages::{Unanswered, unanswered};
pub use policy::{
    App, AppState, Lifetimes, Person, Place, PlainFields, Policy, PublicRoute, Rights, Upstream,
};
pub use preview::{LOCAL_WORKER_FIELD, PreviewAction, PreviewControl, PreviewPerson};
pub use session::{Handoff, Session, SessionKind};
pub use text::Hash;

use flow::Stop;
use identity::{Token, TokenFor};
use pages::{Code, refuse};
use session::Cookie;

/// A request that needs more rounds than this is a defect of the core, not of the request.
const MOST_ROUNDS: u8 = 8;

/// What is fixed for one gateway.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The gateway (`gtw_…`). It goes into every hash, so nothing of one gateway is worth anything at
    /// another one in the same program.
    pub gateway: String,
    /// The workspace it belongs to (`wks_…`).
    pub workspace: String,
    /// Whose first policy document it takes. From then on the store says whose.
    pub pin: Pin,
    /// The host of the home, in normal form.
    pub home: String,
    /// Where the gateway runs.
    pub profile: Profile,
    /// What stands in front of it.
    pub entry: Entry,
    /// Which ways to an app it has.
    pub reach: Reach,
}

/// Where a gateway runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// On the internet, behind `https`.
    Web,
    /// On this computer (S2 section 8): plain HTTP on one port, cookies under names of their own.
    Local {
        /// The port.
        port: u16,
    },
}

/// The entry in front of the gateway, as it was named at installation. Only what it adds is believed.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    /// Its addresses, or ranges of them.
    pub ranges: Vec<String>,
    /// It comes over a local socket that only it can open.
    pub local_socket: bool,
}

impl Profile {
    const fn scheme(self) -> &'static str {
        match self {
            Self::Web => "https",
            Self::Local { .. } => "http",
        }
    }

    /// A host as it stands in an address.
    fn authority(self, host: &str) -> String {
        match self {
            Self::Web => host.to_owned(),
            Self::Local { port } => format!("{host}:{port}"),
        }
    }

    const fn cookies(self) -> ever_app_route::CookieProfile {
        match self {
            Self::Web => ever_app_route::CookieProfile::Web,
            Self::Local { .. } => ever_app_route::CookieProfile::Local,
        }
    }

    /// The name of a cookie of the gateway, and whether it is for `https` only.
    const fn cookie(self, which: Cookie) -> (&'static str, bool) {
        match (self, which) {
            (Self::Web, Cookie::App) => ("__Host-ever_app", true),
            (Self::Web, Cookie::Home) => ("__Host-ever_home", true),
            (Self::Web, Cookie::State) => ("__Host-ever_state", true),
            (Self::Local { .. }, Cookie::App) => ("ever_app_local", false),
            (Self::Local { .. }, Cookie::Home) => ("ever_home_local", false),
            (Self::Local { .. }, Cookie::State) => ("ever_state_local", false),
        }
    }
}

/// One gateway in the memory of one copy of the program. Everything here can be lost: it comes back
/// from the policy and the store.
pub struct Core {
    settings: Settings,
    policy: Option<Arc<dyn Policy>>,
    known: document::Known,
    sessions: HashMap<Hash, (Session, Millis)>,
    tokens: HashMap<TokenFor, Token>,
    keys: KeyTable,
    keys_read_at: Millis,
    floods: floods::Floods,
}

impl Core {
    /// A gateway that knows no policy yet and therefore lets nobody in.
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        Self {
            known: document::Known::default(),
            settings,
            policy: None,
            sessions: HashMap::new(),
            tokens: HashMap::new(),
            keys: KeyTable::default(),
            keys_read_at: 0,
            floods: floods::Floods::default(),
        }
    }

    /// The policy that new events are judged by; what has begun ends with the one it began with. A shell
    /// does not call this: the core does it when it takes a document ([`Event::Policy`]). It is open for
    /// tests that want other rules.
    pub fn set_policy(&mut self, policy: Option<Arc<dyn Policy>>) {
        self.policy = policy;
    }

    /// Begins an event. `now` and `random` stay the same until it ends.
    pub fn start(&mut self, event: Event, now: Millis, random: [u8; 64]) -> (Flow, Step) {
        self.begin(event, now, random, PreviewPerson::Visitor)
    }

    fn begin(
        &mut self,
        event: Event,
        now: Millis,
        random: [u8; 64],
        preview: PreviewPerson,
    ) -> (Flow, Step) {
        let mut flow = Flow::new(event, now, random, self.policy.clone());
        flow.preview = preview;
        flow.known = self.known.revision;
        let step = self.go(&mut flow);
        (flow, step)
    }

    /// Goes on with the answers, one for each need, in their order.
    pub fn resume(&mut self, flow: &mut Flow, answers: Vec<Answered>) -> Step {
        flow.rounds = flow.rounds.saturating_add(1);
        if !flow.take(answers) || flow.rounds > MOST_ROUNDS {
            return Step::Done(Box::new(said(flow, Code::Fault)));
        }
        self.go(flow)
    }

    fn go(&mut self, flow: &mut Flow) -> Step {
        let end = match &flow.event {
            Event::Request(head) => self.request(flow, head),
            Event::Recover(head) => self.recover(flow, head),
            Event::Claim { head, fingerprint } => self.first_claim(flow, head, fingerprint),
            Event::StillOpen(open) => self.still_open(flow, open),
            Event::Policy(offer) => self.take_policy(flow, offer),
            Event::Probe(order) => self.probe(flow, order),
            Event::Timer => self.timer(flow),
        };
        match end {
            Ok(decision) => Step::Done(Box::new(decision)),
            Err(Stop::Done(decision)) => Step::Done(decision),
            Err(Stop::Refuse(code)) => Step::Done(Box::new(said(flow, code))),
            Err(Stop::Need(needs)) => {
                flow.asked.clone_from(&needs);
                Step::Need(needs)
            }
        }
    }

    /// The web origin of a host of this gateway.
    fn origin(&self, host: &str) -> String {
        let profile = self.settings.profile;
        format!("{}://{}", profile.scheme(), profile.authority(host))
    }
}

/// How a refusal reaches whoever waits for this event.
fn said(flow: &Flow, code: Code) -> Decision {
    match &flow.event {
        Event::Request(head) | Event::Claim { head, .. } | Event::Recover(head) => {
            let page = head.wants_a_page();
            Decision::Answer(refuse(code, &flow.request_id(), page, Vec::new()))
        }
        Event::StillOpen(_) | Event::Policy(_) | Event::Probe(_) => {
            Decision::End { code: code.code() }
        }
        Event::Timer => Decision::Rest,
    }
}
