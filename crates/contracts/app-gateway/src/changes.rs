//! Signed gateway-local changes. A delivery receipt never advances the
//! gateway's acknowledgement. Only a signed policy can do that.

use crate::LocalChange;
use serde::{Deserialize, Serialize};

/// Bounds one request, including the sizes of identifiers below.
pub const BATCH_MAX: usize = 32;

/// A contiguous part of one gateway's history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    /// Must match the gateway that signed this request.
    pub gateway: String,
    /// The workspace in this gateway's last accepted signed policy.
    pub workspace: String,
    /// The entry just before this batch, or none when starting at one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<LocalChange>,
    /// Entries in their original order.
    pub entries: Vec<Entry>,
}

/// A gateway administrator's local action. No names, addresses or credentials.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// A rising number and independent random id.
    pub change: LocalChange,
    /// Opaque local person id. It confers no workspace authority.
    pub who: String,
    /// Time in milliseconds on the gateway. Never used to order changes.
    pub at: u64,
    /// What changed.
    pub effect: Effect,
}

/// Exact effects, with no arbitrary properties or grant payloads.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Effect {
    /// Removed from this gateway.
    Remove {
        /// Local person id.
        person: String,
    },
    /// Closed at this gateway.
    Close {
        /// The app.
        app: String,
        /// Only this environment.
        environment: String,
    },
    /// Sign-in suspended.
    Pause {
        /// Local person id.
        person: String,
    },
    /// A local hold lifted. No authority to lift a control-plane restriction.
    Resume {
        /// Local person id.
        person: String,
    },
    /// Browser sessions ended locally.
    EndSessions {
        /// Local person id.
        person: String,
    },
}

/// How the control plane received one signed delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    /// Stored, including identical redelivery after a lost response.
    Stored,
    /// Inconsistent with this gateway's current enrollment or history.
    Conflict,
    /// No handler is configured.
    Unavailable,
}

fn opaque(id: &str, prefix: &str) -> bool {
    id.len() <= 128
        && id.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        })
}

/// Whether an entry's number and random id are safe to send over the link.
#[must_use]
pub fn valid_marker(change: &LocalChange) -> bool {
    change.number > 0
        && i64::try_from(change.number).is_ok()
        && change.id.strip_prefix("lch_").is_some_and(|id| {
            id.len() == 24
                && id
                    .bytes()
                    .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
        })
}

impl Entry {
    /// Only opaque identifiers in the signed feed, even if a local store
    /// contains an old free-form value.
    #[must_use]
    pub fn valid(&self) -> bool {
        if !valid_marker(&self.change) || !opaque(&self.who, "per_") {
            return false;
        }
        match &self.effect {
            Effect::Remove { person }
            | Effect::Pause { person }
            | Effect::Resume { person }
            | Effect::EndSessions { person } => person != &self.who && opaque(person, "per_"),
            Effect::Close { app, environment } => {
                opaque(app, "app_")
                    && (1..=128).contains(&environment.len())
                    && environment.bytes().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b':' | b'.')
                    })
            }
        }
    }
}

impl Batch {
    /// Structural checks shared by the gateway and the receiver. The latter
    /// also checks the previous entry and every id against durable history.
    #[must_use]
    pub fn valid_for(&self, gateway: &str) -> bool {
        if self.gateway != gateway
            || !opaque(gateway, "gtw_")
            || !opaque(&self.workspace, "wks_")
            || !(1..=BATCH_MAX).contains(&self.entries.len())
            || self.after.as_ref().is_some_and(|c| !valid_marker(c))
        {
            return false;
        }
        let mut last = self.after.as_ref().map_or(0, |c| c.number);
        let mut ids = std::collections::BTreeSet::new();
        if let Some(after) = &self.after {
            ids.insert(&after.id);
        }
        self.entries.iter().all(|entry| {
            last += 1;
            entry.valid() && entry.change.number == last && ids.insert(&entry.change.id)
        })
    }
}
