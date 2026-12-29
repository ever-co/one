//! Administration on this gateway only. Access reports read the in-force
//! document, never a body that claims an identity, group or grant. A local
//! pause can only narrow that document. A resume removes just that pause.
use super::{Change, Local, asked, is_id};
use crate::{
    AppState, AuditLine, Core, Flow, Place, Policy, Reply,
    document::InForce,
    flow::Go,
    pages::{self, Code},
};
use ever_app_policy::{PolicyCaller, PolicyDocument, PolicyPerson, PolicyState, Taken};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Summary,
    List,
    Grants,
    Check,
    Pause,
    Resume,
    EndSessions,
}

/// What numbered local changes can do without modifying a signed grant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Intervention {
    /// Deny this person's sign-in even across a new policy.
    Pause {
        /// The target of the change.
        person: String,
    },
    /// Lift this gateway's hold if the current signed policy allows it.
    Resume {
        /// The target of the change.
        person: String,
    },
    /// Revoke this person's existing browser sessions only.
    EndSessions {
        /// The target of the change.
        person: String,
    },
}

impl Change {
    /// A target that may not be the locally enrolled owner. The store
    /// checks that identity in the transaction recording the change.
    #[must_use]
    pub fn target<'a>(&'a self, audit: &[AuditLine]) -> Option<&'a str> {
        if !audit
            .iter()
            .any(|line| line.change.as_ref() == Some(&self.change.id))
        {
            return None;
        }
        if let Some(Taken::Person { person }) = &self.change.takes {
            return Some(person);
        }
        match self.intervention.as_ref()? {
            Intervention::Pause { person }
            | Intervention::Resume { person }
            | Intervention::EndSessions { person } => Some(person),
        }
    }

    pub(super) fn ended_person(&self, audit: &[AuditLine]) -> Option<&str> {
        match self.intervention {
            Some(Intervention::EndSessions { .. }) => self.target(audit),
            _ => None,
        }
    }
}

impl Local {
    fn paused(&self) -> BTreeSet<&str> {
        let mut held = BTreeSet::new();
        for change in &self.changes {
            match &change.intervention {
                Some(Intervention::Pause { person }) => {
                    held.insert(person.as_str());
                }
                Some(Intervention::Resume { person }) => {
                    held.remove(person.as_str());
                }
                _ => {}
            }
        }
        held
    }

    /// Reapply after the regular widening checks, including on restart.
    /// An omitted person must not slip through a source-wide grant.
    pub(super) fn apply_pauses(&self, document: &mut PolicyDocument) {
        let mut held = self.paused();
        if held.is_empty() {
            return;
        }
        for person in &mut document.people {
            if held.remove(person.id.as_str()) && person.status == "active" {
                person.status = "paused".into();
            }
        }
        document
            .people
            .extend(held.into_iter().map(|id| PolicyPerson {
                id: id.into(),
                status: "paused".into(),
                groups: Vec::new(),
            }));
    }
}

/// The policy's admins group does not distinguish an owner from another
/// administrator. Do not guess which one can be safely suspended.
pub(super) fn protect_admins(policy: &PolicyDocument, person: &str) -> Go<()> {
    if policy
        .people
        .iter()
        .any(|p| p.id == person && p.groups.iter().any(|g| g == "admins"))
    {
        return Err(Code::NoAccess.into());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonChange {
    revision: u64,
    person: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Collection {
    People,
    Groups,
    Apps,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    revision: u64,
    collection: Collection,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grants {
    revision: u64,
    app: String,
    environment: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    revision: u64,
    app: String,
    environment: String,
    person: String,
}

fn current(given: u64, flow: &Flow) -> Go<()> {
    if given == flow.known {
        Ok(())
    } else {
        Err(Code::ChangedMeanwhile.into())
    }
}

fn batch<T>(
    flow: &Flow,
    source: &[T],
    offset: Option<usize>,
    limit: Option<usize>,
    render: impl Fn(&T) -> Value,
) -> Go<Value> {
    let offset = offset.unwrap_or_default();
    let limit = limit.unwrap_or(50);
    if !(1..=100).contains(&limit) || offset > source.len() {
        return Err(Code::BadRequest.into());
    }
    let items: Vec<_> = source.iter().skip(offset).take(limit).map(render).collect();
    let end = offset.saturating_add(items.len());
    Ok(json!({
        "revision": flow.known,
        "items": items,
        "next": (end < source.len()).then_some(end)
    }))
}

fn list(flow: &Flow, policy: &PolicyDocument, local: &Local, query: &List) -> Go<Value> {
    current(query.revision, flow)?;
    let (offset, limit) = (query.offset, query.limit);
    match query.collection {
        Collection::People => {
            let paused = local.paused();
            batch(flow, &policy.people, offset, limit, |p| {
                json!({
                    "id": p.id, "status": p.status, "groups": p.groups,
                    "pausedHere": paused.contains(p.id.as_str())
                })
            })
        }
        Collection::Groups => batch(flow, &policy.groups, offset, limit, |g| {
            json!({
                "id": g.id, "name": g.name, "hasClaim": g.claim.is_some()
            })
        }),
        Collection::Apps => batch(flow, &policy.apps, offset, limit, |a| {
            json!({
                "id": a.id, "environment": a.environment,
                "state": a.state.unwrap_or(PolicyState::Ready),
                "default": a.access.default, "adminsMayOpen": a.access.admins_may_open != Some(false),
                "roles": a.access.roles, "grants": a.grants.len()
            })
        }),
    }
}

fn grants(flow: &Flow, policy: &InForce, query: &Grants) -> Go<Value> {
    current(query.revision, flow)?;
    let app = policy
        .policy()
        .app(&query.app, &query.environment)
        .ok_or(Code::NotFound)?;
    batch(flow, &app.grants, query.offset, query.limit, |g| {
        json!({
            "subject": g.subject, "role": g.role, "until": g.until, "mailDomain": g.mail_domain
        })
    })
}

/// Check directory-based rights for a normal authenticated request. Never
/// assume a verified email, a sign-in source or an external group claim.
fn check(flow: &Flow, policy: &InForce, query: &Check) -> Go<Value> {
    current(query.revision, flow)?;
    let signed = policy.policy();
    let person = signed.person(&query.person).ok_or(Code::NotFound)?;
    let app = signed
        .app(&query.app, &query.environment)
        .ok_or(Code::NotFound)?;
    let caller = PolicyCaller::Person {
        id: &person.id,
        source: None,
        verified_mail: None,
        stated_groups: &[],
    };
    let allowed = signed.right_of(app, caller, flow.now);
    let at_host = matches!(
        policy.place(&app.host, flow.now),
        Place::App(here) if here.id == app.id
            && here.environment == app.environment && here.state == AppState::Ready
    );
    let opens =
        person.status == "active" && allowed.is_some() && at_host && policy.is_open(flow.now);
    Ok(json!({
        "revision": flow.known, "basis": "directory", "person": person.id, "status": person.status,
        "app": app.id, "environment": app.environment, "opens": opens,
        "state": app.state.unwrap_or(PolicyState::Ready),
        "readOnly": signed.is_read_only(app, flow.now),
        "viaAdmins": allowed.as_ref().is_some_and(|r| r.via_admins),
        "roles": allowed.map(|r| r.roles).unwrap_or_default()
    }))
}

impl Core {
    pub(crate) fn administer(
        &mut self,
        flow: &Flow,
        action: Action,
        who: &str,
        body: &[u8],
    ) -> Go<Reply> {
        let policy = self.for_admin(flow)?;
        if matches!(action, Action::Resume) && !policy.is_open(flow.now) {
            return Err(Code::PolicyRefused.into());
        }
        let document = policy.document();
        let kept = flow.newest_policy()?.ok_or(Code::PolicyRefused)?;
        current(kept.revision, flow)?;
        let value = match action {
            Action::Summary => json!({
                "revision": flow.known, "version": document.version,
                "people": document.people.len(), "apps": document.apps.len(), "groups": document.groups.len()
            }),
            Action::List => list(flow, document, &kept.local, &asked(body)?)?,
            Action::Grants => grants(flow, policy, &asked(body)?)?,
            Action::Check => check(flow, policy, &asked(body)?)?,
            _ => return self.intervene(flow, who, action, asked(body)?),
        };
        Ok(pages::json(200, &flow.request_id(), &value))
    }

    fn intervene(
        &mut self,
        flow: &Flow,
        who: &str,
        action: Action,
        query: PersonChange,
    ) -> Go<Reply> {
        current(query.revision, flow)?;
        let person = query.person;
        if !is_id(&person) || person == who {
            return Err(Code::BadRequest.into());
        }
        let current = self
            .for_admin(flow)?
            .policy()
            .person(&person)
            .ok_or(Code::NotFound)?;
        let now_active = current.status == "active";
        let now_paused = current.status == "paused";
        self.change_policy(flow, who, |local, received| {
            protect_admins(received, &person)?;
            let named = received
                .people
                .iter()
                .find(|p| p.id == person)
                .ok_or(Code::NotFound)?;
            let held = local.paused().contains(person.as_str());
            let target = Some(person.clone());
            let (action, intervention) = match action {
                Action::Pause if !held && now_active => {
                    ("person.pause", Intervention::Pause { person })
                }
                Action::Resume if held && now_paused && named.status == "active" => {
                    ("person.resume", Intervention::Resume { person })
                }
                Action::EndSessions if now_active => {
                    ("person.end_sessions", Intervention::EndSessions { person })
                }
                _ => return Err(Code::ChangedMeanwhile.into()),
            };
            let change = Some(local.record(flow, who, None, Some(intervention)));
            let audit = AuditLine {
                target,
                change,
                ..flow.audit(who, None, action)
            };
            Ok((Vec::new(), vec![audit]))
        })
    }
}
