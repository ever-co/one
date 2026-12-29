//! What a gateway decides about its policy itself (S2 section 5, rules 5 and 6).
//!
//! An administrator can remove a person or close an app here, also when the control plane is silent, and no
//! later document undoes that without a yes given here. What a document opens is shown here, and with the
//! setting "confirm" it waits for a yes. `ever-app-policy` says what is wider than before; here are the store's
//! side of it and the addresses.

use std::collections::{HashMap, HashSet};

use ever_app_policy as shared;
use ever_app_policy::{LocalChange, PolicyApp, PolicyDocument, Taken, Widening, WideningKind};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use crate::Core;
use crate::document::{InForce, KeptPolicy, is_removed};
use crate::flow::{Flow, Go};
use crate::io::{AuditLine, Millis, Reply, StoreOp};
use crate::pages::{self, Code};

mod access;
pub(crate) use access::Action;
pub use access::Intervention;

const DAY: Millis = 86_400_000;
/// How long an old host still leads to its app or says that the app is gone, and how long another app that
/// comes to the route of an app counts as one that shares it (decisions 32 and 36).
const FORMER: Millis = 30 * DAY;
/// How long a yes can be given to what waits (decision 36).
const WAITS: Millis = 7 * DAY;
/// How long the administrators are shown what was opened.
const SHOWN: Millis = 30 * DAY;

/// What only this gateway knows about its policy. Nothing that comes from outside changes it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Local {
    /// Every change that was made here, the latest at the end.
    pub changes: Vec<Change>,
    /// The document names a change that is not one of these, so it has taken in none of them. The store of
    /// this gateway began anew, or came back from a copy.
    pub changes_unknown: bool,
    /// Whether what a document opens waits for a yes. Only an administrator here switches this off.
    pub confirm: bool,
    /// What waits. It has its old value until then, and the rest of the document counts.
    pub waiting: Vec<Opening>,
    /// What was opened in the last 30 days.
    pub opened: Vec<Opening>,
    /// Apps that left their host or their route in the last 30 days, the latest at the end.
    pub former: Vec<Former>,
}

/// A change that an administrator made here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    /// Its number and id, and what it takes away. After a yes to give that back it takes nothing.
    pub change: LocalChange,
    /// The administrator.
    pub who: String,
    /// When.
    pub at: Millis,
    /// Local restriction or revocation that takes no grant away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intervention: Option<Intervention>,
}

/// Something that a document opens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Opening {
    /// The thing, with its new value.
    pub what: Widening,
    /// Since when it waits or is open.
    pub since: Millis,
    /// Who said yes, when somebody did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub who: Option<String>,
}

/// An app as it was at a host or a route that it has left.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Former {
    /// Its last entry there.
    pub app: PolicyApp,
    /// How long that is remembered.
    pub until: Millis,
    /// It had the host. One that was held back from it is kept for its entry alone.
    pub had_host: bool,
}

/// Whether two entries are of one app at the same place.
fn same_place(a: &PolicyApp, b: &PolicyApp) -> bool {
    (&a.id, &a.environment, &a.host, &a.route) == (&b.id, &b.environment, &b.host, &b.route)
}

impl Local {
    /// The document with everything that was decided here laid over it, against the one that is in force.
    pub(crate) fn over(
        &self,
        received: &PolicyDocument,
        in_force: Option<&PolicyDocument>,
        accepted: &[Widening],
    ) -> shared::PolicyTaken {
        let former: Vec<PolicyApp> = self.former.iter().map(|one| one.app.clone()).collect();
        let changes: Vec<LocalChange> = self.changes.iter().map(|one| one.change.clone()).collect();
        let options = shared::TakeOptions {
            in_force,
            former: &former,
            changes: &changes,
            hold: self.confirm,
            accepted,
        };
        let mut taken = shared::take_policy(received, &options);
        self.apply_pauses(&mut taken.document);
        taken
    }

    /// The document that counts from now on, and what is to be remembered of it. `who` said yes to
    /// `accepted`.
    pub(crate) fn take(
        &mut self,
        received: &PolicyDocument,
        before: Option<&InForce>,
        (who, accepted): (Option<&str>, &[Widening]),
        now: Millis,
    ) -> PolicyDocument {
        self.former.retain(|one| now < one.until);
        let taken = self.over(received, before.map(InForce::document), accepted);
        self.changes_unknown = taken.local_changes_unknown;

        let since: HashMap<&Widening, Millis> = self
            .waiting
            .iter()
            .map(|one| (&one.what, one.since))
            .collect();
        let waiting = taken.waiting.into_iter().map(|what| Opening {
            since: since.get(&what).copied().unwrap_or(now),
            what,
            who: None,
        });
        self.waiting = waiting.collect();

        let again: HashSet<&Widening> = taken.opened.iter().collect();
        self.opened
            .retain(|one| now < one.since.saturating_add(SHOWN) && !again.contains(&one.what));
        let accepted: HashSet<&Widening> = accepted.iter().collect();
        let opened = taken.opened.iter().map(|what| Opening {
            what: what.clone(),
            since: now,
            who: who.filter(|_| accepted.contains(what)).map(Into::into),
        });
        self.opened.extend(opened);

        if let Some(before) = before {
            self.remember(before, &taken.document, now);
        }
        taken.document
    }

    /// Keeps the apps that are at another place in `next`, or in no place any more, as they were.
    fn remember(&mut self, before: &InForce, next: &PolicyDocument, now: Millis) {
        let next: HashMap<(&str, &str), &PolicyApp> = next
            .apps
            .iter()
            .map(|app| ((&*app.id, &*app.environment), app))
            .collect();
        let stays = |app: &PolicyApp| {
            let next = next.get(&(&*app.id, &*app.environment));
            next.is_some_and(|next| !is_removed(next) && same_place(next, app))
        };
        self.former.retain(|one| !stays(&one.app));
        let apps = before.document().apps.iter();
        for app in apps.filter(|app| !is_removed(app) && !stays(app)) {
            self.former.retain(|one| !same_place(&one.app, app));
            self.former.push(Former {
                app: app.clone(),
                until: now.saturating_add(FORMER),
                had_host: before.held(&app.host, now).is_none(),
            });
        }
    }

    /// A new change of the administrator `who`, and its id.
    fn add(&mut self, flow: &Flow, who: &str, takes: Taken) -> String {
        self.record(flow, who, Some(takes), None)
    }

    fn record(
        &mut self,
        flow: &Flow,
        who: &str,
        takes: Option<Taken>,
        intervention: Option<Intervention>,
    ) -> String {
        let last = self.changes.last().map_or(0, |one| one.change.number);
        let id = flow.name("lch_", "change");
        self.changes.push(Change {
            change: LocalChange {
                number: last.saturating_add(1),
                id: id.clone(),
                takes,
            },
            who: who.into(),
            at: flow.now,
            intervention,
        });
        id
    }

    /// The audit line of a yes to this. Every entry has its own: what was opened is shown for 30 days only.
    fn yes(&self, flow: &Flow, who: &str, what: &Widening) -> AuditLine {
        let given = what.grant.as_ref().map(|grant| &grant.subject);
        let target = given.or(what.person.as_ref()).or(what.group.as_ref());
        let mut changes = self.changes.iter().map(|one| &one.change);
        let change = changes.find(|one| Some(one.number) == what.change);
        AuditLine {
            target: target.or(what.app.as_ref()).cloned(),
            change: change.map(|one| one.id.clone()),
            ..flow.audit(who, what.app.as_deref(), "policy.accept")
        }
    }

    /// A yes to give back what was taken here. The changes keep their numbers and take nothing any more.
    fn give_back(&mut self, what: &Widening, who: &str, now: Millis) {
        let Some(taken) = given_back(what) else {
            return;
        };
        for one in &mut self.changes {
            if one.change.takes.as_ref() == Some(&taken) {
                one.change.takes = None;
            }
        }
        self.opened.push(Opening {
            what: what.clone(),
            since: now,
            who: Some(who.into()),
        });
    }
}

/// What was taken here, when a document wants to give it back. That waits also without the setting.
fn given_back(what: &Widening) -> Option<Taken> {
    match what.kind {
        WideningKind::PersonBack => Some(Taken::Person {
            person: what.person.clone()?,
        }),
        WideningKind::AppBack => Some(Taken::App {
            app: what.app.clone()?,
            environment: what.environment.clone()?,
        }),
        _ => None,
    }
}

/// A yes to exactly these.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accept {
    accept: Vec<Widening>,
}

/// The setting. Whoever switches it off opens what waits, and therefore names it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    on: bool,
    #[serde(default)]
    accept: Vec<Widening>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemovePerson {
    person: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseApp {
    app: String,
    environment: String,
}

/// Each entry once: a request names exactly what it opens, and each of those has one line in the audit.
fn once(accept: &[Widening]) -> bool {
    let named: HashSet<&Widening> = accept.iter().collect();
    named.len() == accept.len()
}

fn asked<T: DeserializeOwned>(body: &[u8]) -> Go<T> {
    serde_json::from_slice(body).map_err(|_| Code::BadRequest.into())
}

/// How an id of a person can look. It does not have to be in the document: somebody can come in by a grant to
/// their source.
fn is_id(text: &str) -> bool {
    (1..=128).contains(&text.len()) && text.bytes().all(|c| c.is_ascii_graphic())
}

/// What the administrators are shown: what waits, what was opened, what was changed here, and whether
/// documents are refused.
pub(crate) fn shown(flow: &Flow) -> Go<Reply> {
    let kept = flow.kept_policy(0)?.ok_or(Code::PolicyRefused)?;
    let refused = flow.refusals()?;
    let refused = refused.filter(|one| one.last.after == kept.version);
    let in_force = InForce::new(kept.in_force.clone(), &kept.local.former);
    let local = &kept.local;
    let until = |one: &Opening| one.since.saturating_add(WAITS);
    let waiting = local.waiting.iter();
    let waiting: Vec<_> = waiting
        .map(|one| json!({ "what": one.what, "since": one.since, "until": until(one) }))
        .collect();
    let shown = json!({
        "version": kept.version,
        "confirm": local.confirm,
        "waiting": waiting,
        "opened": local.opened,
        "heldHosts": in_force.all_held(flow.now),
        "changes": local.changes,
        "changesUnknown": local.changes_unknown,
        "refused": refused,
    });
    Ok(pages::json(200, &flow.request_id(), &shown))
}

impl Core {
    /// A yes to what waits. It counts for what somebody saw: when something else waits by now, nothing is
    /// opened.
    pub(crate) fn accept_openings(&mut self, flow: &Flow, who: &str, body: &[u8]) -> Go<Reply> {
        let Accept { accept } = asked(body)?;
        if !once(&accept) {
            return Err(Code::BadRequest.into());
        }
        self.change_policy(flow, who, |local, _| {
            let can = local.waiting.iter();
            let can = can.filter(|one| flow.now < one.since.saturating_add(WAITS));
            let can: HashSet<&Widening> = can.map(|one| &one.what).collect();
            if accept.is_empty() || !accept.iter().all(|what| can.contains(what)) {
                return Err(Code::BadRequest.into());
            }
            let audit = accept.iter().map(|what| local.yes(flow, who, what));
            let audit = audit.collect();
            for what in &accept {
                local.give_back(what, who, flow.now);
            }
            Ok((accept, audit))
        })
    }

    pub(crate) fn set_confirm(&mut self, flow: &Flow, who: &str, body: &[u8]) -> Go<Reply> {
        let Confirm { on, accept } = asked(body)?;
        // Switching it on opens nothing: a request that names something to open is not understood.
        if (on && !accept.is_empty()) || !once(&accept) {
            return Err(Code::BadRequest.into());
        }
        let action = if on {
            "policy.confirm.on"
        } else {
            "policy.confirm.off"
        };
        let mut audit = vec![flow.audit(who, None, action)];
        self.change_policy(flow, who, |local, _| {
            local.confirm = on;
            if on {
                return Ok((Vec::new(), audit));
            }
            // What was taken here goes on waiting, also without the setting.
            let opens = local.waiting.iter().map(|one| &one.what);
            let opens: HashSet<&Widening> =
                opens.filter(|what| given_back(what).is_none()).collect();
            if opens != accept.iter().collect() {
                return Err(Code::BadRequest.into());
            }
            audit.extend(accept.iter().map(|what| local.yes(flow, who, what)));
            Ok((accept, audit))
        })
    }

    /// Nobody removes themself, so there is always somebody left who can give a yes.
    pub(crate) fn remove_person(&mut self, flow: &Flow, who: &str, body: &[u8]) -> Go<Reply> {
        let RemovePerson { person } = asked(body)?;
        if person == who {
            return Err(Code::NotYourself.into());
        }
        if !is_id(&person) {
            return Err(Code::BadRequest.into());
        }
        self.change_policy(flow, who, |local, received| {
            access::protect_admins(received, &person)?;
            let target = Some(person.clone());
            let change = Some(local.add(flow, who, Taken::Person { person }));
            let audit = AuditLine {
                target,
                change,
                ..flow.audit(who, None, "person.remove")
            };
            Ok((Vec::new(), vec![audit]))
        })
    }

    pub(crate) fn close_app(&mut self, flow: &Flow, who: &str, body: &[u8]) -> Go<Reply> {
        let CloseApp { app, environment } = asked(body)?;
        self.change_policy(flow, who, |local, received| {
            let is_it = |one: &&PolicyApp| one.id == app && one.environment == environment;
            let found = received.apps.iter().find(is_it);
            found.filter(|one| !is_removed(one)).ok_or(Code::NotFound)?;
            let audit = flow.audit(who, Some(&app), "app.close");
            let target = Some(app.clone());
            let change = Some(local.add(flow, who, Taken::App { app, environment }));
            let audit = AuditLine {
                target,
                change,
                ..audit
            };
            Ok((Vec::new(), vec![audit]))
        })
    }

    /// Changes what this gateway decides itself, and puts the document it has received in force anew. `change`
    /// gives what `who` said yes to, and the lines for the audit.
    fn change_policy(
        &mut self,
        flow: &Flow,
        who: &str,
        change: impl FnOnce(&mut Local, &PolicyDocument) -> Go<(Vec<Widening>, Vec<AuditLine>)>,
    ) -> Go<Reply> {
        let kept = flow.newest_policy()?.ok_or(Code::PolicyRefused)?;
        // What cannot be read any more cannot be laid over anything.
        let received = self
            .received(flow, kept)?
            .map_err(|_| Code::PolicyRefused)?;
        let received = received.document();
        let mut local = kept.local.clone();
        let (accepted, audit) = change(&mut local, received)?;
        let before = InForce::new(kept.in_force.clone(), &kept.local.former);
        let yes = (Some(who), &*accepted);
        let in_force = local.take(received, Some(&before), yes, flow.now);
        let next = KeptPolicy {
            revision: kept.revision.saturating_add(1),
            in_force,
            local,
            ..kept.clone()
        };
        let done = json!({ "waiting": next.local.waiting.len() });
        if !self.put_policy(flow, Some(&before), next, audit)? {
            // What was asked for was decided on what was shown before, and that has changed.
            return Err(Code::ChangedMeanwhile.into());
        }
        Ok(pages::json(200, &flow.request_id(), &done))
    }

    /// Writes what counts from now on, in place of what was read in this event. Whoever may not sign in any
    /// more loses every session in the same step. `false`: another copy was first, and nothing was written.
    pub(crate) fn put_policy(
        &mut self,
        flow: &Flow,
        before: Option<&InForce>,
        next: KeptPolicy,
        audit: Vec<AuditLine>,
    ) -> Go<bool> {
        let revision = next.revision;
        let in_force = InForce::new(next.in_force.clone(), &next.local.former);
        let mut ends = in_force.shuts_out(before);
        let revoked = next
            .local
            .changes
            .last()
            .and_then(|last| last.ended_person(&audit));
        if let Some(person) = revoked {
            ends.push(person.to_owned());
            self.forget(&crate::Who::Person(person.to_owned()));
        }
        let put = StoreOp::PolicyPut {
            was: revision.saturating_sub(1),
            ends,
            policy: Box::new(next),
        };
        if !flow.write(put, audit)? {
            return Ok(false);
        }
        self.learn(revision, Ok(in_force));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small numbers in a fixed order.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, many: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % many
        }

        fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[usize::try_from(self.below(of.len() as u64)).unwrap()]
        }

        fn some(&mut self, of: &[&str]) -> Vec<String> {
            let of = of.iter().filter(|_| self.below(2) == 0);
            of.map(|one| (*one).to_owned()).collect()
        }
    }

    /// A document with few names, so that two of them are often about the same thing.
    fn document(dice: &mut Dice, version: u64) -> PolicyDocument {
        let mut apps = Vec::new();
        for id in ["app_a", "app_b", "app_c"] {
            if dice.below(5) == 0 {
                continue;
            }
            let subjects = dice.some(&["per_1", "grp_1", "members", "source:src_1", "app:app_b"]);
            let grants = subjects.iter().map(|subject| {
                let mut grant = json!({ "subject": subject, "role": dice.one(&["user", "admin"]) });
                if dice.below(3) == 0 {
                    grant["until"] =
                        json!(dice.one(&["2027-01-01T00:00:00Z", "2028-01-01T00:00:00Z"]));
                }
                grant
            });
            let grants: Vec<_> = grants.collect();
            let paths = dice.some(&["/a/*", "/b", "/c/d"]);
            let paths: Vec<_> = paths
                .iter()
                .map(|path| json!({ "path": path, "tokenOnly": path == "/b" }))
                .collect();
            apps.push(json!({
                "id": id,
                "environment": "production",
                "host": format!("{}.example.com", dice.one(&["one", "two", "three"])),
                "route": { "inner": format!("{}.inner.test", dice.one(&["one", "two", "three"])) },
                "state": dice.one(&["ready", "ready", "paused", "off", "removed"]),
                "access": {
                    "default": dice.one(&["invited", "members", "signed-in", "public"]),
                    "publicRoutes": paths,
                    "roles": ["admin", "user"],
                    "adminsMayOpen": dice.below(2) == 0,
                    "foreignOrigins": dice.some(&["https://a.example.net", "https://b.example.net"]),
                    "frameable": dice.some(&["https://a.example.net"]),
                },
                "grants": grants,
                "closedPaths": dice.some(&["/x", "/y"]),
                "checkPaths": dice.some(&["/healthz", "/readyz"]),
            }));
        }
        let mut people = Vec::new();
        for id in ["per_1", "per_2", "per_3"] {
            let status = dice.one(&["active", "active", "paused"]);
            let groups = dice.some(&["admins", "members", "grp_1"]);
            people.push(json!({ "id": id, "status": status, "groups": groups }));
        }
        let mut group = json!({ "id": "grp_1", "name": "Writers" });
        if dice.below(2) == 0 {
            group["claim"] = json!(dice.one(&["writers", "readers"]));
        }
        let document = json!({
            "protocol": 1,
            "gateway": "gtw_1",
            "version": version,
            "localSeen": { "number": dice.below(4), "id": dice.one(&["lch_1", "lch_2", "lch_3"]) },
            "issuedAt": "2026-12-19T08:00:00Z",
            "staleAfter": "P7D",
            "refuseAfter": "P30D",
            "workspace": "wks_1",
            "owner": "cp_one",
            "signIn": {
                "lifetimes": { "app": dice.one(&["P1D", "P7D"]), "home": dice.one(&["P7D", "P30D"]) },
                "secondFactor": dice.one(&["off", "admins", "everyone"]),
                "failClosed": dice.below(2) == 0,
            },
            "apps": apps,
            "people": people,
            "groups": [group],
        });
        serde_json::from_value(document).unwrap()
    }

    fn changes(dice: &mut Dice) -> Vec<Change> {
        let takes = [
            Some(Taken::Person {
                person: "per_1".into(),
            }),
            None,
            Some(Taken::App {
                app: "app_a".into(),
                environment: "production".into(),
            }),
        ];
        let many = usize::try_from(dice.below(4)).unwrap();
        let changes = (1..).zip(takes).take(many);
        let changes = changes.map(|(number, takes)| Change {
            change: LocalChange {
                number,
                id: format!("lch_{number}"),
                takes,
            },
            who: "per_3".into(),
            at: 0,
            intervention: None,
        });
        changes.collect()
    }

    /// A copy of the program that reads the store decides like the one that wrote it, through any row of
    /// documents, with and without the setting.
    #[test]
    fn what_is_read_again_is_what_was_decided() {
        let mut dice = Dice(88);
        let mut waited = 0;
        for _ in 0..400 {
            let mut local = Local {
                confirm: dice.below(3) > 0,
                changes: changes(&mut dice),
                ..Local::default()
            };
            let mut before: Option<InForce> = None;
            for version in 1..8 {
                let now = version * 8 * DAY;
                let received = document(&mut dice, version);
                let counts = local.take(&received, before.as_ref(), (None, &[]), now);
                let again = local.over(&received, Some(&counts), &[]);
                assert_eq!(again.document, counts);
                let what: Vec<_> = local.waiting.iter().map(|one| one.what.clone()).collect();
                assert_eq!(again.waiting, what);
                assert_eq!(again.opened, []);
                waited += what.len();
                before = Some(InForce::new(counts, &local.former));
            }
        }
        assert!(waited > 1000, "{waited}");
    }

    /// What the store says is in force has no signature. Whatever stands there, nobody gets more than the
    /// signed document gives. One thing is left out: whether a public path is for tokens only. Neither way is
    /// the wider one, so the old one stays while the new one waits.
    #[test]
    fn the_store_gives_nothing_that_was_not_signed() {
        let mut dice = Dice(88);
        for _ in 0..4000 {
            let received = document(&mut dice, 2);
            let made_up = document(&mut dice, 2);
            let local = Local {
                confirm: dice.below(2) == 0,
                changes: changes(&mut dice),
                ..Local::default()
            };
            let counts = local.over(&received, Some(&made_up), &[]).document;
            let against = Local {
                confirm: true,
                ..Local::default()
            };
            let more = against.over(&counts, Some(&received), &[]);
            assert_eq!(more.waiting, [], "{received:?}\n{made_up:?}");
        }
    }
}
