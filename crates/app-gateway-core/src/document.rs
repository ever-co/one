//! The policy document on its way into force (S2 section 5).
//!
//! The control plane offers a signed head. It is judged before one part is fetched, then the document is
//! taken as a whole or not at all: whatever is wrong with it, the one in force stays. `ever-app-policy`
//! reads and checks the document and looks up rights in it; here are the order of the steps, what the
//! store keeps, and what a change of the document means for sessions and old hosts. What this gateway
//! decides about its policy itself is in `local`.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use ever_app_policy as shared;
use ever_app_policy::{
    AppRoute, PolicyApp, PolicyDocument, PolicyExpected, PolicyReason, PolicyRefusal, SignedHead,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::Core;
use crate::flow::{Flow, Go};
use crate::io::{Bytes, Decision, Millis, StoreOp, Who};
use crate::local::{Former, Local};
use crate::pages::Code;
use crate::policy::{
    App, AppState, Lifetimes, Person, Place, PlainFields, Policy, PublicRoute, Rights, Upstream,
};

/// Whose documents a gateway takes. The first one comes from the installation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    /// A public JWK.
    pub key: Map<String, Value>,
    /// The control plane (`cp_…`).
    pub owner: String,
}

/// The signed head of a document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    /// Its bytes, as they were signed.
    pub head: Bytes,
    /// The signature of the pinned key.
    pub signature: Bytes,
    /// The signature of the next key, when the head announces one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_signature: Option<Bytes>,
}

impl Offer {
    fn signed(&self) -> SignedHead<'_> {
        SignedHead {
            head: &self.head.0,
            signature: &self.signature.0,
            next_signature: self.next_signature.as_ref().map(|bytes| &*bytes.0),
        }
    }
}

/// One part of a document, by the digest that its head names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// `sha256:…`
    pub digest: String,
    /// The bytes. The core checks them against the digest.
    pub bytes: Bytes,
}

/// The document in the store of the gateway, with everything that is needed to read it again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeptPolicy {
    /// It goes up with every change of anything here.
    pub revision: u64,
    /// The highest version this gateway has ever taken.
    pub version: u64,
    /// The signed head.
    pub offer: Offer,
    /// The parts.
    pub parts: Vec<Part>,
    /// What counted when the document was taken. It is read again with this: after a change of the key the
    /// new one has not signed the old way.
    pub taken_with: Pin,
    /// What counts for the next document.
    pub pin: Pin,
    /// The document as it counts: without what waits, and with the changes that were made here. The next
    /// one is compared with this.
    pub in_force: PolicyDocument,
    /// What this gateway decides itself.
    pub local: Local,
}

/// Why a document was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// The version that was in force then, 0 without one.
    pub after: u64,
    /// The word of S2 section 5.
    pub reason: String,
    /// The field that is wrong, as a JSON Pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// When.
    pub at: Millis,
}

/// What was refused since the last document that was taken. Without it, a gateway that refuses everything
/// looks like one that is offered nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusals {
    /// The last one.
    pub last: Refusal,
    /// How many there were.
    pub count: u64,
}

/// What a copy of the program has learned from the store.
#[derive(Default)]
pub(crate) struct Known {
    /// The revision that it had.
    pub(crate) revision: u64,
    in_force: Option<Arc<InForce>>,
    /// The version of the document of the store when it cannot be read here, and why. The one before goes on
    /// counting.
    unread: Option<(u64, PolicyRefusal)>,
}

/// The document that decides now.
pub(crate) struct InForce {
    policy: shared::Policy,
    /// By host.
    apps: HashMap<String, Arc<App>>,
    /// Who had a host before, by host too. Of two the later one counts.
    former: HashMap<String, Former>,
}

impl InForce {
    pub(crate) const fn policy(&self) -> &shared::Policy {
        &self.policy
    }
    pub(crate) fn new(document: PolicyDocument, former: &[Former]) -> Self {
        let policy = shared::Policy::new(document);
        let apps = policy.document().apps.iter();
        let apps = apps.map(|app| (app.host.clone(), Arc::new(app_of(app))));
        let former = former.iter().filter(|one| one.had_host).cloned();
        Self {
            apps: apps.collect(),
            former: former.map(|one| (one.app.host.clone(), one)).collect(),
            policy,
        }
    }

    pub(crate) const fn document(&self) -> &PolicyDocument {
        self.policy.document()
    }

    /// Whose host this still is, when no app or another one is there now. For 30 days the host leads to the
    /// app that had it, and the other one is held back (S2 section 6): old links, open pages and what
    /// browsers keep for this name are not meant for it.
    pub(crate) fn held(&self, host: &str, now: Millis) -> Option<&Former> {
        let former = self.former.get(host).filter(|one| now < one.until)?;
        let app = self.apps.get(host);
        app.is_none_or(|app| app.id != former.app.id)
            .then_some(former)
    }

    /// The hosts in the document that are still kept for another app.
    pub(crate) fn all_held(&self, now: Millis) -> Vec<String> {
        let hosts = self.policy.document().apps.iter().map(|app| &app.host);
        let held = hosts.filter(|host| self.held(host, now).is_some());
        held.cloned().collect()
    }

    /// Who could sign in until now and cannot any more, or is not in the document any more. Their sessions
    /// end, so that an old one does not count again when a later document lets them in.
    pub(crate) fn shuts_out(&self, before: Option<&Self>) -> Vec<String> {
        let people = before.iter().flat_map(|one| &one.document().people);
        let gone = people.filter(|one| is_active(one) && self.policy.person(&one.id).is_none());
        let shut = self.document().people.iter();
        let shut = shut
            .filter(|one| !is_active(one) && before.is_none_or(|before| before.is_active(&one.id)));
        gone.chain(shut).map(|person| person.id.clone()).collect()
    }

    fn entry(&self, app: &App) -> Option<&PolicyApp> {
        self.policy.app(&app.id, &app.environment)
    }
}

fn is_active(person: &shared::PolicyPerson) -> bool {
    person.status == "active"
}

pub(crate) fn is_removed(app: &PolicyApp) -> bool {
    app.state == Some(shared::PolicyState::Removed)
}

/// An entry of the document, as a request needs it.
fn app_of(app: &PolicyApp) -> App {
    let access = &app.access;
    let names = app.sign_in.as_ref();
    let names = names.filter(|sign_in| sign_in.mode == shared::SignInMode::Headers);
    let names = names.and_then(|sign_in| sign_in.headers.clone());
    App {
        id: app.id.clone(),
        environment: app.environment.clone(),
        host: app.host.clone(),
        to: match &app.route {
            shared::AppRoute::Binding(name) => Upstream::Binding(name.clone()),
            shared::AppRoute::Inner(id) => Upstream::Inner(id.clone()),
            shared::AppRoute::Service(address) => Upstream::Service(address.clone()),
            shared::AppRoute::Port(port) => Upstream::Port(*port),
        },
        everybody: access.default == shared::PolicyDefault::Public,
        public_routes: access
            .public_routes
            .iter()
            .map(|route| PublicRoute {
                path: route.path.clone(),
                methods: route.methods.clone(),
                token_only: route.token_only == Some(true),
            })
            .collect(),
        closed_paths: app.closed_paths.clone().unwrap_or_default(),
        foreign_origins: access.foreign_origins.clone().unwrap_or_default(),
        frameable: access.frameable.clone().unwrap_or_default(),
        cross_origin_files: access.resource_policy == Some(shared::ResourcePolicy::CrossOrigin),
        answers_preflight: access.cors == Some(shared::PolicyCors::App),
        plain: names.map_or_else(PlainFields::default, |names| PlainFields {
            user: names.user,
            email: names.email,
            name: names.name,
            roles: names.roles,
        }),
        state: match app.state {
            None | Some(shared::PolicyState::Ready) => AppState::Ready,
            Some(shared::PolicyState::Deploying) => AppState::Deploying,
            Some(shared::PolicyState::NeedsSetup) => AppState::NeedsSetup,
            Some(shared::PolicyState::Paused | shared::PolicyState::Off) => AppState::Closed,
            Some(shared::PolicyState::Removed) => AppState::Removed,
        },
    }
}

impl Policy for InForce {
    fn place(&self, host: &str, now: Millis) -> Place {
        let at = |host: &str| self.apps.get(host).map(Arc::clone);
        let Some(former) = self.held(host, now) else {
            return at(host).map_or(Place::Nowhere, Place::App);
        };
        let app = self.policy.app(&former.app.id, &former.app.environment);
        match app.filter(|app| !is_removed(app)) {
            None => Place::Gone,
            Some(app) if self.held(&app.host, now).is_none() => Place::Moved {
                host: app.host.clone(),
            },
            // Its new host is kept for another app, so there is nowhere to lead to.
            Some(app) => Place::Closed(Arc::new(App {
                host: host.to_owned(),
                ..app_of(app)
            })),
        }
    }

    fn is_open(&self, now: Millis) -> bool {
        !self.policy.sign_in().fail_closed || self.policy.age(now) != shared::PolicyAge::Expired
    }

    fn is_active(&self, person: &str) -> bool {
        // Somebody whom the document does not name can come in by a grant to their source.
        self.policy.person(person).is_none_or(is_active)
    }

    fn is_admin(&self, person: &str) -> bool {
        let person = self.policy.person(person).filter(|one| is_active(one));
        person.is_some_and(|person| person.groups.iter().any(|group| group == "admins"))
    }

    fn rights(&self, app: &App, person: &Person, now: Millis) -> Option<Rights> {
        let stated: Vec<&str> = person.stated_groups.iter().map(String::as_str).collect();
        let caller = shared::PolicyCaller::Person {
            id: &person.id,
            source: Some(&person.source),
            verified_mail: person.email.as_deref().filter(|_| person.email_verified),
            stated_groups: &stated,
        };
        let right = self.policy.right_of(self.entry(app)?, caller, now)?;
        Some(Rights {
            roles: right.roles.into_iter().map(Into::into).collect(),
            admin_by_group: right.via_admins,
        })
    }

    fn peer(&self, app: &App, host: &str, now: Millis) -> Option<bool> {
        if self.held(host, now).is_some() {
            return None;
        }
        self.policy.peer(self.entry(app)?, host, now)
    }

    fn has_peer(&self, app: &App, now: Millis) -> bool {
        let app = self.entry(app);
        app.is_some_and(|app| self.policy.has_peer(app, now))
    }

    fn is_read_only(&self, app: &App, now: Millis) -> bool {
        let app = self.entry(app);
        app.is_some_and(|app| self.policy.is_read_only(app, now))
    }

    fn lifetimes(&self) -> Lifetimes {
        let rules = self.policy.sign_in();
        Lifetimes {
            home: rules.home,
            app: rules.app,
            admin: rules.admin,
            fresh: rules.fresh,
        }
    }
}

/// Runs a reader of the crate, which checks signatures through a function that answers at once. Here the
/// shell checks them, so a question without an answer stops the rules, whatever the reader made of it.
fn read<T>(
    flow: &Flow,
    reader: impl FnOnce(&dyn Fn(&Map<String, Value>, &[u8], &[u8]) -> bool) -> Result<T, PolicyRefusal>,
) -> Go<Result<T, PolicyRefusal>> {
    let stopped = Cell::new(None);
    let result = reader(&|key, signature, text| {
        flow.verified(key, signature, text).unwrap_or_else(|stop| {
            stopped.set(Some(stop));
            false
        })
    });
    stopped.into_inner().map_or(Ok(result), Err)
}

fn part_of<'a>(parts: &'a [Part], digest: &str) -> Option<&'a [u8]> {
    let part = parts.iter().find(|part| part.digest == digest);
    part.map(|part| &*part.bytes.0)
}

impl Core {
    /// The exact in-memory policy in force for this event. A fresh read
    /// cannot mix an older administrator check with a newer directory.
    pub(crate) fn for_admin(&self, flow: &Flow) -> Go<&InForce> {
        if self.known.revision != flow.known {
            return Err(Code::ChangedMeanwhile.into());
        }
        if self.known.unread.is_some() {
            return Err(Code::PolicyRefused.into());
        }
        self.known
            .in_force
            .as_deref()
            .ok_or_else(|| Code::PolicyRefused.into())
    }

    fn expected<'a>(&'a self, pin: &'a Pin, newer_than: u64) -> PolicyExpected<'a> {
        PolicyExpected {
            gateway: &self.settings.gateway,
            workspace: &self.settings.workspace,
            owner: &pin.owner,
            key: &pin.key,
            newer_than,
        }
    }

    /// Reads the document in the store as it was signed, with what counted when it was taken.
    pub(crate) fn received(
        &self,
        flow: &Flow,
        kept: &KeptPolicy,
    ) -> Go<Result<shared::Policy, PolicyRefusal>> {
        let expected = self.expected(&kept.taken_with, kept.version.saturating_sub(1));
        let parts = |digest: &str| part_of(&kept.parts, digest);
        let read = read(flow, |verify| {
            shared::read_policy(kept.offer.signed(), parts, expected, verify, None)
        })?;
        Ok(read.map(|read| read.policy))
    }

    /// Goes on with this from now on, unless something newer was learned meanwhile. When the document cannot
    /// be read (its version, and why), the one before stays, but nothing older than `revision` counts any more.
    pub(crate) fn learn(&mut self, revision: u64, read: Result<InForce, (u64, PolicyRefusal)>) {
        if revision <= self.known.revision {
            return;
        }
        if revision > self.known.revision.saturating_add(1) {
            // Somebody may have been out and in again in between, so every session is read anew.
            self.sessions.clear();
        }
        self.known.revision = revision;
        let in_force = match read {
            Ok(in_force) => Arc::new(in_force),
            Err(unread) => {
                self.known.unread = Some(unread);
                return;
            }
        };
        self.known.unread = None;
        let before = self.known.in_force.replace(Arc::clone(&in_force));
        for person in in_force.shuts_out(before.as_deref()) {
            self.forget(&Who::Person(person));
        }
        self.set_policy(Some(in_force));
    }

    /// Puts the document of the store in force, when it is newer: at the start of the program, and when
    /// another copy of it wrote one. What the store says is in force has no signature, so it is compared with
    /// the signed one again: it can hold something back, and gives nobody a right that was not signed.
    pub(crate) fn learn_policy(&mut self, flow: &Flow) -> Go<()> {
        let Some(kept) = flow.kept_policy(flow.known)? else {
            return Ok(());
        };
        let read = self.received(flow, kept)?;
        let read = read.map(|received| {
            let local = &kept.local;
            let taken = local.over(received.document(), Some(&kept.in_force), &[]);
            InForce::new(taken.document, &local.former)
        });
        self.learn(kept.revision, read.map_err(|why| (kept.version, why)));
        Ok(())
    }

    /// What this copy has to say as long as it cannot read the document of the store.
    pub(crate) fn unreadable(&self) -> Option<Decision> {
        let (version, refusal) = self.known.unread.clone()?;
        let in_force = self.known.in_force.as_deref();
        Some(Decision::PolicyUnreadable {
            version,
            in_force: in_force.map(|one| one.document().version),
            reason: refusal.reason.as_str(),
            path: refusal.path,
        })
    }

    /// Takes a document, or refuses it and keeps the one in force.
    pub(crate) fn take_policy(&mut self, flow: &Flow, offer: &Offer) -> Go<Decision> {
        let kept = flow.newest_policy()?;
        let (revision, version) = kept.map_or((0, 0), |kept| (kept.revision, kept.version));
        let pin = kept.map_or(&self.settings.pin, |kept| &kept.pin).clone();
        let expected = self.expected(&pin, version);
        let head = read(flow, |verify| {
            shared::read_policy_head(offer.signed(), expected, verify)
        })?;
        let head = match head {
            Ok(head) => head,
            Err(refusal) => return refuse(flow, version, refusal),
        };
        let parts = flow.parts(&head.parts)?;
        let of = |digest: &str| part_of(parts, digest);
        let read = read(flow, |verify| {
            shared::read_policy(offer.signed(), of, expected, verify, None)
        })?;
        let read = match read {
            Ok(read) => read,
            Err(refusal) => return refuse(flow, version, refusal),
        };
        let received = read.policy.document();
        let reach = self.settings.reach;
        if let Some(at) = received
            .apps
            .iter()
            .position(|app| !reach.serves(&app.route))
        {
            let refusal = PolicyRefusal {
                reason: PolicyReason::Form,
                path: Some(format!("/apps/{at}/route")),
            };
            return refuse(flow, version, refusal);
        }

        let before = kept.map(|kept| InForce::new(kept.in_force.clone(), &kept.local.former));
        let mut local = kept.map(|kept| kept.local.clone()).unwrap_or_default();
        let in_force = local.take(received, before.as_ref(), (None, &[]), flow.now);
        let taken = Decision::PolicyTaken {
            version: received.version,
            held: InForce::new(in_force.clone(), &local.former).all_held(flow.now),
            waiting: local.waiting.len(),
            changes_unknown: local.changes_unknown,
        };
        let audit = flow.audit(&pin.owner, None, "policy.take");
        let next = KeptPolicy {
            revision: revision.saturating_add(1),
            version: received.version,
            offer: offer.clone(),
            parts: parts.to_vec(),
            pin: Pin {
                key: read
                    .head
                    .next
                    .map_or_else(|| pin.key.clone(), |next| next.key),
                owner: received.owner.clone(),
            },
            taken_with: pin,
            in_force,
            local,
        };
        if !self.put_policy(flow, before.as_ref(), next, vec![audit])? {
            // Another copy was first; the timer learns what it wrote.
            return Err(Code::Unavailable.into());
        }
        Ok(taken)
    }
}

/// Refuses what was offered after the document `after`, and remembers that.
fn refuse(flow: &Flow, after: u64, refusal: PolicyRefusal) -> Go<Decision> {
    let last = Refusal {
        after,
        reason: refusal.reason.as_str().into(),
        path: refusal.path.clone(),
        at: flow.now,
    };
    flow.write(StoreOp::PolicyRefused { last }, Vec::new())?;
    Ok(refused(refusal))
}

/// The refusal as the report names it.
fn refused(refusal: PolicyRefusal) -> Decision {
    Decision::PolicyRefused {
        reason: refusal.reason.as_str(),
        path: refusal.path,
    }
}

/// Where a gateway runs, as far as it decides which ways to an app it has. A document with another one is
/// refused: an app that nobody can reach would look like one that is broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// At the edge: bindings, and apps inside the same program.
    Edge,
    /// In a cluster: its services.
    Cluster,
    /// A plain process, or on a person's own computer: ports.
    Machine,
    /// On a node (decision 8): the edge proxy's inner listener, which has each app's upstreams and picks
    /// the app's route by the field `X-Ever-Route`, its id. The document names the port as for a machine.
    Node,
}

impl Reach {
    const fn serves(self, route: &AppRoute) -> bool {
        matches!(
            (self, route),
            (Self::Edge, AppRoute::Binding(_) | AppRoute::Inner(_))
                | (Self::Cluster, AppRoute::Service(_))
                | (Self::Machine | Self::Node, AppRoute::Port(_))
        )
    }
}
