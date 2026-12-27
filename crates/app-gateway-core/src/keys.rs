//! The keys that sign identity tokens, and the timer that changes them (S2 section 4, decision 59).
//!
//! A new key is published a day before it signs and stays a day after its last use, so an app that keeps
//! the key set for ten minutes never meets a signature it cannot check. The whole table is written in
//! one step and only over the revision that was read: of two copies of the gateway one changes it.

use serde::{Deserialize, Serialize};

use crate::Core;
use crate::flow::{Flow, Go, Stop};
use crate::io::{AuditLine, Decision, Millis, Reply, StoreOp};
use crate::pages::{Code, json};
use crate::text::sha256;

const DAY: Millis = 86_400_000;
/// How long one key signs.
const SIGNS: Millis = 90 * DAY;
/// How long it is published before.
const AHEAD: Millis = DAY;
/// How long it stays after it was replaced: a day, and the few minutes its last tokens live.
const AFTER: Millis = DAY + 180_000;
/// How long a copy of the program trusts the table in its memory.
const KEPT: Millis = 60_000;

/// One key of the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    /// Its thumbprint, the `kid` of a token.
    pub id: String,
    /// The public point, as in a JWK.
    pub x: String,
    /// The other half.
    pub y: String,
    /// The private part, sealed by the shell.
    pub sealed: Vec<u8>,
    /// What it is used for now.
    pub state: KeyState,
    /// Since when.
    pub since: Millis,
}

/// The life of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyState {
    /// Apps learn it, nothing is signed with it yet.
    Published,
    /// It signs. There is at most one.
    Signing,
    /// Its last tokens are still checked.
    Retired,
    /// Not to be trusted any more.
    Withdrawn,
}

/// All keys, and the number of the table's last change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyTable {
    /// Goes up with each change.
    pub revision: u64,
    /// The keys.
    pub keys: Vec<Key>,
}

impl KeyTable {
    fn signing(&self) -> Option<&Key> {
        self.keys.iter().find(|key| key.state == KeyState::Signing)
    }

    /// Whether a token of this key may still be sent.
    pub(crate) fn holds(&self, id: &str) -> bool {
        self.keys
            .iter()
            .any(|key| key.id == id && matches!(key.state, KeyState::Signing | KeyState::Retired))
    }
}

fn age(key: &Key, now: Millis) -> Millis {
    now.saturating_sub(key.since)
}

/// What time makes of the table: keys that have served leave, and the next one starts when it is due.
/// Says too whether a new key is missing.
fn pass(keys: &[Key], now: Millis) -> (Vec<Key>, bool) {
    let mut keys: Vec<Key> = keys.to_vec();
    keys.retain(|key| {
        matches!(key.state, KeyState::Published | KeyState::Signing) || age(key, now) < AFTER
    });
    let signing = keys
        .iter()
        .find(|key| key.state == KeyState::Signing)
        .map(|key| age(key, now));
    // Without a signing key nobody can be let in, so the next one does not wait for its day.
    let due = signing.is_none_or(|age| age >= SIGNS);
    let next = keys
        .iter()
        .filter(|key| {
            key.state == KeyState::Published && (signing.is_none() || age(key, now) >= AHEAD)
        })
        .min_by_key(|key| key.since)
        .map(|key| key.id.clone());
    if let (true, Some(next)) = (due, next) {
        for key in &mut keys {
            let to = match key.state {
                KeyState::Signing => KeyState::Retired,
                KeyState::Published if key.id == next => KeyState::Signing,
                _ => continue,
            };
            (key.state, key.since) = (to, now);
        }
        return (keys, false);
    }
    let published = keys.iter().any(|key| key.state == KeyState::Published);
    let missing = !published && signing.is_none_or(|age| age >= SIGNS.saturating_sub(AHEAD));
    (keys, missing)
}

impl Core {
    /// The key that signs now.
    pub(crate) fn signing_key(&mut self, flow: &Flow) -> Go<String> {
        self.learn_keys(flow)?;
        self.keys
            .signing()
            .map(|key| key.id.clone())
            .ok_or(Code::Unavailable.into())
    }

    /// Reads the table again when the one in memory is old. When the store is away the old one goes on:
    /// its keys are still the gateway's own.
    fn learn_keys(&mut self, flow: &Flow) -> Go<()> {
        let fresh = flow.now.saturating_sub(self.keys_read_at) < KEPT;
        if fresh && self.keys.signing().is_some() {
            return Ok(());
        }
        match flow.keys() {
            Ok(table) => {
                self.keys = table.clone();
                self.keys_read_at = flow.now;
                Ok(())
            }
            Err(Stop::Refuse(_)) if self.keys.signing().is_some() => Ok(()),
            Err(stop) => Err(stop),
        }
    }

    /// The public key set, for apps.
    pub(crate) fn key_set(&mut self, flow: &Flow) -> Go<Reply> {
        self.learn_keys(flow)?;
        let trusted = self
            .keys
            .keys
            .iter()
            .filter(|key| key.state != KeyState::Withdrawn);
        let keys: Vec<_> = trusted
            .map(|key| {
                serde_json::json!({
                    "kty": "EC", "crv": "P-256", "x": key.x, "y": key.y, "use": "sig", "alg": "ES256", "kid": key.id,
                })
            })
            .collect();
        let mut reply = json(
            200,
            &flow.request_id(),
            &serde_json::json!({ "keys": keys }),
        );
        for (name, value) in &mut reply.fields {
            if name == "Cache-Control" {
                *value = "public, max-age=300".into();
            }
        }
        Ok(reply)
    }

    /// The start of the program, and then every minute. Another copy may have taken a document meanwhile, and
    /// what it takes away counts here within a minute.
    pub(crate) fn timer(&mut self, flow: &Flow) -> Go<Decision> {
        match self.every_minute(flow) {
            // The store is away. The next minute does it.
            Ok(()) | Err(Stop::Refuse(_)) => Ok(self.unreadable().unwrap_or(Decision::Rest)),
            Err(stop) => Err(stop),
        }
    }

    fn every_minute(&mut self, flow: &Flow) -> Go<()> {
        self.learn_policy(flow)?;
        let table = flow.keys()?;
        let audit = flow.audit("gateway", None, "key.change");
        self.put_keys(flow, table, pass(&table.keys, flow.now), audit)?;
        Ok(())
    }

    /// Takes a key out of use at once (decision 59). Apps stop trusting it when they read the key set
    /// again, at most ten minutes later. `who` wants it. `None`: there is no such key. Another copy that
    /// changed the keys at the same moment: `changed_meanwhile` (S2 section 6), and nothing is written.
    pub(crate) fn withdraw_key(&mut self, flow: &Flow, who: &str, id: &str) -> Go<Option<()>> {
        let table = flow.keys()?;
        let mut keys = table.keys.clone();
        let Some(key) = keys
            .iter_mut()
            .find(|key| key.id == id && key.state != KeyState::Withdrawn)
        else {
            return Ok(None);
        };
        (key.state, key.since) = (KeyState::Withdrawn, flow.now);
        let audit = AuditLine {
            target: Some(id.into()),
            ..flow.audit(who, None, "key.withdraw")
        };
        if self.put_keys(flow, table, pass(&keys, flow.now), audit)? {
            self.tokens.retain(|_, token| token.key != id);
            Ok(Some(()))
        } else {
            Err(Code::ChangedMeanwhile.into())
        }
    }

    /// Writes the table, with a new key when one is missing. `false`: another copy was first.
    fn put_keys(
        &mut self,
        flow: &Flow,
        table: &KeyTable,
        (mut keys, missing): (Vec<Key>, bool),
        mut audit: AuditLine,
    ) -> Go<bool> {
        if missing {
            let (x, y, sealed) = flow.new_key()?;
            let first = !keys.iter().any(|key| key.state == KeyState::Signing);
            keys.push(Key {
                id: sha256(&format!(
                    r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#
                ))
                .to_string(),
                x: x.into(),
                y: y.into(),
                sealed: sealed.into(),
                state: if first {
                    KeyState::Signing
                } else {
                    KeyState::Published
                },
                since: flow.now,
            });
        }
        let next = KeyTable {
            revision: table.revision.saturating_add(1),
            keys,
        };
        // The line names the key that is new here, or that signs from now on.
        let known = |key: &&Key| {
            let mut before = table.keys.iter();
            before.any(|old| {
                old.id == key.id
                    && (old.state, key.state) != (KeyState::Published, KeyState::Signing)
            })
        };
        let new = next.keys.iter().find(|key| !known(key));
        audit.target = audit.target.or_else(|| new.map(|key| key.id.clone()));
        let written = if next.keys == table.keys {
            self.keys = table.clone();
            true
        } else if flow.write(
            StoreOp::KeysPut {
                was: table.revision,
                keys: next.keys.clone(),
            },
            vec![audit],
        )? {
            self.keys = next;
            true
        } else {
            false
        };
        if written {
            self.keys_read_at = flow.now;
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, state: KeyState, since: Millis) -> Key {
        Key {
            id: id.into(),
            x: id.into(),
            y: id.into(),
            sealed: Vec::new(),
            state,
            since,
        }
    }

    /// A-H67-27: a year on the fake clock, minute by minute where something happens, with an app that keeps
    /// the key set for ten minutes and asks once more only when it meets an unknown key.
    #[test]
    fn a_year_of_changes_never_shows_an_app_a_key_it_does_not_know() {
        let mut keys: Vec<Key> = Vec::new();
        let (mut made, mut changes) = (0, 0);
        let mut published_first = std::collections::HashMap::new();
        let mut now = 1_000_000;
        let mut signer = String::new();
        while now < 365 * DAY {
            let (mut next, missing) = pass(&keys, now);
            if missing {
                made += 1;
                let state = if next.iter().any(|k| k.state == KeyState::Signing) {
                    KeyState::Published
                } else {
                    KeyState::Signing
                };
                next.push(key(&format!("k{made}"), state, now));
                published_first.insert(format!("k{made}"), now);
            }
            let signing: Vec<_> = next
                .iter()
                .filter(|k| k.state == KeyState::Signing)
                .collect();
            assert_eq!(signing.len(), 1, "at {now}: {next:?}");
            if signing[0].id != signer {
                changes += 1;
                if !signer.is_empty() {
                    assert!(
                        now - published_first[&signing[0].id] >= DAY,
                        "published a day before it signs"
                    );
                    let old = next
                        .iter()
                        .find(|k| k.id == signer)
                        .expect("the old key stays");
                    assert_eq!(old.state, KeyState::Retired);
                }
                signer.clone_from(&signing[0].id);
            }
            keys = next;
            now += 3_600_000;
        }
        assert_eq!(
            (made, changes),
            (5, 5),
            "one key at first, then one each 90 days"
        );
        assert!(keys.len() <= 2);
    }

    #[test]
    fn a_retired_key_stays_a_day_after_its_last_token() {
        let keys = [
            key("new", KeyState::Signing, 0),
            key("old", KeyState::Retired, 0),
        ];
        assert_eq!(pass(&keys, DAY + 150_000).0.len(), 2);
        assert_eq!(pass(&keys, AFTER).0.len(), 1);
    }

    /// A gateway that was off for months is late with the next key. The old one signs a day longer then.
    #[test]
    fn a_late_key_still_waits_its_day() {
        let late = SIGNS + 10 * DAY;
        let (mut keys, missing) = pass(&[key("old", KeyState::Signing, 0)], late);
        assert!(missing);
        keys.push(key("new", KeyState::Published, late));
        let signer = |now| {
            let (keys, _) = pass(&keys, now);
            let signing = keys.iter().find(|key| key.state == KeyState::Signing);
            signing.unwrap().id.clone()
        };
        assert_eq!(signer(late + DAY - 1), "old");
        assert_eq!(signer(late + DAY), "new");
    }

    #[test]
    fn a_withdrawn_signer_is_followed_at_once() {
        let keys = [
            key("bad", KeyState::Withdrawn, 10),
            key("next", KeyState::Published, 5),
        ];
        let (after, missing) = pass(&keys, 10);
        assert!(!missing);
        assert_eq!(
            after[1].state,
            KeyState::Signing,
            "the next one does not wait for its day"
        );
        assert!(
            pass(&keys[..1], 10).1,
            "and without a next one a new key is made"
        );
    }

    /// Two copies of the gateway on one clock make the same choice, so the second write changes nothing.
    #[test]
    fn the_same_table_and_time_give_the_same_next_table() {
        let keys = [
            key("a", KeyState::Signing, 0),
            key("b", KeyState::Published, SIGNS - AHEAD),
        ];
        assert_eq!(pass(&keys, SIGNS), pass(&keys, SIGNS));
        assert_eq!(pass(&keys, SIGNS).0[1].state, KeyState::Signing);
        assert_eq!(pass(&keys, SIGNS - 1).0[0].state, KeyState::Signing);
    }
}
