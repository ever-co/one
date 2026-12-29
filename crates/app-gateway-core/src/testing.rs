//! What the unit tests share: one app, one administrator, and a shell that writes down what it is asked.

use std::sync::Arc;

use crate::flow::{Flow, Go, Stop};
use crate::io::{Answered, Decision, Event, Head, Millis, Need, Peer, StoreOp};
use crate::policy::{App, Lifetimes, Person, Place, Policy, Rights};
use crate::{Core, Entry, KeyTable, Pin, Profile, Reach, Settings};

pub(crate) const HOME: &str = "apps.example.com";
pub(crate) const APP: &str = "notes.example.com";

/// Everybody may open the one app, and `per_ada` is an administrator.
pub(crate) struct OneApp;

impl Policy for OneApp {
    fn place(&self, host: &str, _: Millis) -> Place {
        if host != APP {
            return Place::Nowhere;
        }
        Place::App(Arc::new(App {
            id: "app_notes".into(),
            environment: "production".into(),
            host: APP.into(),
            ..App::default()
        }))
    }

    fn is_open(&self, _: Millis) -> bool {
        true
    }

    fn is_active(&self, person: &str) -> bool {
        person != "per_gone"
    }

    fn is_admin(&self, person: &str) -> bool {
        person == "per_ada"
    }

    fn rights(&self, _: &App, _: &Person, _: Millis) -> Option<Rights> {
        Some(Rights {
            roles: vec!["user".into()],
            admin_by_group: false,
        })
    }

    fn peer(&self, _: &App, _: &str, _: Millis) -> Option<bool> {
        None
    }

    fn has_peer(&self, _: &App, _: Millis) -> bool {
        false
    }

    fn is_read_only(&self, _: &App, _: Millis) -> bool {
        false
    }

    fn lifetimes(&self) -> Lifetimes {
        Lifetimes::default()
    }
}

pub(crate) fn core() -> Core {
    let mut core = Core::new(Settings {
        gateway: "gtw_1".into(),
        workspace: "wks_1".into(),
        pin: Pin::default(),
        home: HOME.into(),
        profile: Profile::Web,
        entry: Entry::default(),
        reach: Reach::Edge,
    });
    core.set_policy(Some(Arc::new(OneApp)));
    core
}

pub(crate) fn head(method: &str, host: &str, path: &str, fields: &[(&str, &str)]) -> Head {
    Head {
        method: method.into(),
        host: host.into(),
        path: path.into(),
        query: None,
        fields: fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).into()))
            .collect(),
        peer: Peer::LocalSocket,
    }
}

/// A store that is empty and takes everything.
pub(crate) fn answer(need: &Need) -> Answered {
    match need {
        Need::Store { op, .. } => match op {
            StoreOp::SessionGet { .. } => Answered::Session(None),
            StoreOp::HandoffTake { .. } => Answered::Handoff(None),
            StoreOp::ProbeUse { .. } => Answered::Stale,
            StoreOp::KeysGet => Answered::Keys(KeyTable::default()),
            StoreOp::PolicyGet { .. } => Answered::Policy(None),
            _ => Answered::Done,
        },
        Need::Sign { .. } => Answered::Signature(vec![0; 64]),
        Need::MakeKey => Answered::Key {
            x: "x".into(),
            y: "y".into(),
            sealed: Vec::new(),
        },
        Need::Verify { .. } => Answered::Verified(false),
        Need::Parts { .. } => Answered::Parts(Vec::new()),
        Need::Body { .. } => Answered::Body(Some(Vec::new())),
    }
}

/// Runs an event to its end. Returns everything that was asked.
pub(crate) fn run(
    core: &mut Core,
    event: Event,
    now: Millis,
    mut answer: impl FnMut(&Need) -> Answered,
) -> (Vec<Need>, Decision) {
    let (mut flow, mut step) = core.start(event, now, [7; 64]);
    let mut asked = Vec::new();
    loop {
        match step {
            crate::Step::Done(decision) => return (asked, *decision),
            crate::Step::Need(needs) => {
                let answers = needs.iter().map(&mut answer).collect();
                asked.extend(needs);
                step = core.resume(&mut flow, answers);
            }
        }
    }
}

/// The same for rules that no address leads to yet.
pub(crate) fn run_rules<T>(
    flow: &mut Flow,
    mut rules: impl FnMut(&Flow) -> Go<T>,
) -> (Vec<Need>, Go<T>) {
    let mut asked = Vec::new();
    loop {
        match rules(flow) {
            Err(Stop::Need(needs)) => {
                flow.asked.clone_from(&needs);
                assert!(flow.take(needs.iter().map(answer).collect()));
                asked.extend(needs);
            }
            end => return (asked, end),
        }
    }
}
