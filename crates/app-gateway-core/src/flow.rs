//! One event on its way. The shell holds it between two steps, so an event whose caller has gone leaves
//! nothing behind in the core.
//!
//! The rules read like ordinary code: where they need something they ask for it, and what nobody has
//! answered yet ends the run with the question. With the answer the same rules run again from the top
//! and get further. Time and random bytes are fixed per event, so they take the same way; an answer is
//! found by its question, so each step in the store happens once.

use std::cell::Cell;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::document::{KeptPolicy, Part, Refusals};
use crate::io::{Answered, AuditLine, Bytes, Decision, Event, Millis, Need, StoreOp};
use crate::keys::KeyTable;
use crate::pages::Code;
use crate::policy::Policy;
use crate::session::{Handoff, Session};
use crate::text::{Hash, digest};

/// Why the rules stopped.
pub(crate) enum Stop {
    /// They need answers first.
    Need(Vec<Need>),
    /// They have decided.
    Done(Box<Decision>),
    /// They refuse; the caller of the rules knows how to say it.
    Refuse(Code),
}

impl From<Code> for Stop {
    fn from(code: Code) -> Self {
        Self::Refuse(code)
    }
}

impl From<Decision> for Stop {
    fn from(decision: Decision) -> Self {
        Self::Done(Box::new(decision))
    }
}

/// A value of the rules, or the reason why they stop here.
pub(crate) type Go<T> = Result<T, Stop>;

/// One event on its way.
pub struct Flow {
    pub(crate) event: Event,
    pub(crate) preview: crate::PreviewPerson,
    pub(crate) now: Millis,
    pub(crate) policy: Option<Arc<dyn Policy>>,
    /// The revision of the policy that this copy of the program knew when the event began. Another event may
    /// learn a newer one meanwhile.
    pub(crate) known: u64,
    random: [u8; 64],
    told: Vec<(Need, Answered)>,
    pub(crate) asked: Vec<Need>,
    pub(crate) rounds: u8,
    /// It has been counted against its limit.
    pub(crate) counted: Cell<bool>,
}

impl Flow {
    pub(crate) fn new(
        event: Event,
        now: Millis,
        random: [u8; 64],
        policy: Option<Arc<dyn Policy>>,
    ) -> Self {
        Self {
            event,
            preview: crate::PreviewPerson::Visitor,
            now,
            policy,
            known: 0,
            random,
            told: Vec::new(),
            asked: Vec::new(),
            rounds: 0,
            counted: Cell::new(false),
        }
    }

    /// Takes the answers to what was asked. `false`: there are not as many as questions.
    pub(crate) fn take(&mut self, answers: Vec<Answered>) -> bool {
        let fits = answers.len() == self.asked.len();
        self.told
            .extend(std::mem::take(&mut self.asked).into_iter().zip(answers));
        fits
    }

    /// 32 bytes for one use, different for every use and every event.
    pub(crate) fn random(&self, purpose: &str) -> Hash {
        digest(purpose, &[&self.random])
    }

    /// The name of this request, for people, logs and the app.
    pub(crate) fn request_id(&self) -> String {
        self.name("req_", "request")
    }

    /// A new name for one use.
    pub(crate) fn name(&self, kind: &str, purpose: &str) -> String {
        let Hash(bytes) = self.random(purpose);
        let hex = bytes.iter().take(12).map(|b| format!("{b:02x}"));
        std::iter::once(kind.to_owned()).chain(hex).collect()
    }

    pub(crate) fn audit(&self, who: &str, app: Option<&str>, action: &'static str) -> AuditLine {
        AuditLine {
            at: self.now,
            request: self.request_id(),
            who: who.into(),
            app: app.map(Into::into),
            action,
            target: None,
            change: None,
            admin_by_group: false,
        }
    }

    fn ask(&self, need: Need) -> Go<&Answered> {
        match self.told.iter().find(|(n, _)| *n == need) {
            Some((_, Answered::Away)) => Err(Code::Unavailable.into()),
            Some((_, answer)) => Ok(answer),
            None => Err(Stop::Need(vec![need])),
        }
    }

    pub(crate) fn read(&self, op: StoreOp) -> Go<&Answered> {
        self.ask(Need::Store {
            op,
            audit: Vec::new(),
        })
    }

    pub(crate) fn session(&self, hash: Hash) -> Go<Option<&Session>> {
        match self.read(StoreOp::SessionGet { hash })? {
            Answered::Session(found) => Ok(found.as_deref()),
            _ => Err(Code::Fault.into()),
        }
    }

    /// Takes a code out of the store; the audit list holds who used it.
    pub(crate) fn handoff(&self, hash: Hash) -> Go<Option<&Handoff>> {
        match self.read(StoreOp::HandoffTake { hash })? {
            Answered::Handoff(found) => Ok(found.as_deref()),
            _ => Err(Code::Fault.into()),
        }
    }

    pub(crate) fn keys(&self) -> Go<&KeyTable> {
        match self.read(StoreOp::KeysGet)? {
            Answered::Keys(table) => Ok(table),
            _ => Err(Code::Fault.into()),
        }
    }

    /// A change in the store. `false`: it was too late.
    pub(crate) fn write(&self, op: StoreOp, audit: Vec<AuditLine>) -> Go<bool> {
        match self.ask(Need::Store { op, audit })? {
            Answered::Done => Ok(true),
            Answered::Stale => Ok(false),
            Answered::Protected => Err(Code::NoAccess.into()),
            _ => Err(Code::Fault.into()),
        }
    }

    pub(crate) fn sign(&self, key: &str, text: &str) -> Go<&[u8]> {
        match self.ask(Need::Sign {
            key: key.into(),
            text: text.into(),
        })? {
            Answered::Signature(bytes) if bytes.len() == 64 => Ok(bytes),
            _ => Err(Code::Fault.into()),
        }
    }

    /// A new key: `x`, `y` and the sealed private part.
    pub(crate) fn new_key(&self) -> Go<(&str, &str, &[u8])> {
        match self.ask(Need::MakeKey)? {
            Answered::Key { x, y, sealed } => Ok((x, y, sealed)),
            _ => Err(Code::Fault.into()),
        }
    }

    /// The policy of the store, when its revision is higher than this one.
    pub(crate) fn kept_policy(&self, newer_than: u64) -> Go<Option<&KeptPolicy>> {
        match self.read(StoreOp::PolicyGet { newer_than })? {
            Answered::Policy(found) => Ok(found.as_deref()),
            _ => Err(Code::Fault.into()),
        }
    }

    /// The policy of the store, to change it. A store that has less than this copy of the program knew came
    /// back from a copy. People have to see that, so nothing is built on it.
    pub(crate) fn newest_policy(&self) -> Go<Option<&KeptPolicy>> {
        let kept = self.kept_policy(0)?;
        if kept.map_or(0, |kept| kept.revision) < self.known {
            return Err(Code::Unavailable.into());
        }
        Ok(kept)
    }

    pub(crate) fn refusals(&self) -> Go<Option<&Refusals>> {
        match self.read(StoreOp::PolicyRefusals)? {
            Answered::Refusals(found) => Ok(found.as_ref()),
            _ => Err(Code::Fault.into()),
        }
    }

    pub(crate) fn verified(
        &self,
        key: &Map<String, Value>,
        signature: &[u8],
        text: &[u8],
    ) -> Go<bool> {
        let need = Need::Verify {
            key: key.clone(),
            signature: Bytes(signature.into()),
            text: Bytes(text.into()),
        };
        match self.ask(need)? {
            Answered::Verified(good) => Ok(*good),
            _ => Err(Code::Fault.into()),
        }
    }

    pub(crate) fn parts(&self, digests: &[String]) -> Go<&[Part]> {
        let digests = digests.to_vec();
        match self.ask(Need::Parts { digests })? {
            Answered::Parts(parts) => Ok(parts),
            _ => Err(Code::Fault.into()),
        }
    }

    pub(crate) fn body(&self, limit: usize) -> Go<&[u8]> {
        match self.ask(Need::Body { limit })? {
            Answered::Body(Some(body)) if body.len() <= limit => Ok(body),
            Answered::Body(_) => Err(Code::TooLarge.into()),
            _ => Err(Code::Fault.into()),
        }
    }
}
