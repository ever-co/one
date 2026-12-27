//! Typed identifiers.
//!
//! Every id is a ULID — sortable by creation time, unguessable, and 26 characters on the wire —
//! wrapped in its own type so a workspace id can never be passed where an account id is expected.
//! The wrapping is free at runtime and catches a whole class of tenancy bug at compile time.

use core::fmt;
use core::str::FromStr;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use ulid::Ulid;

/// A ULID greater than every one this process got here before.
///
/// `Ulid::new()` is random within a millisecond, so two ids of the same millisecond sort either
/// way. Use this for rows that are read back in id order. The order holds within one process only,
/// and an id can be guessed from the one before it, so it must never serve as a secret.
#[must_use]
pub fn ordered_ulid() -> Ulid {
    static LAST: Mutex<Ulid> = Mutex::new(Ulid::nil());

    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    *last = following(*last, Ulid::new());
    *last
}

/// `fresh` when it is of a later millisecond than `last`, else the ULID right after `last`: the two
/// share a millisecond, or the system clock was set back. A millisecond whose random part is used
/// up continues in the next one.
fn following(last: Ulid, fresh: Ulid) -> Ulid {
    if fresh.timestamp_ms() > last.timestamp_ms() {
        return fresh;
    }
    last.increment()
        .unwrap_or_else(|| Ulid::from_parts(last.timestamp_ms() + 1, fresh.random()))
}

macro_rules! typed_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Ulid);

        impl $name {
            /// A fresh id.
            #[must_use]
            pub fn new() -> Self {
                Self(Ulid::new())
            }

            /// Wraps an existing ULID.
            #[must_use]
            pub const fn from_ulid(ulid: Ulid) -> Self {
                Self(ulid)
            }

            /// The underlying ULID.
            #[must_use]
            pub const fn ulid(self) -> Ulid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = ulid::DecodeError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Ulid::from_string(s).map(Self)
            }
        }
    };
}

typed_id!(
    /// A person's account.
    AccountId
);
typed_id!(
    /// A workspace (a team, elsewhere called an "organization"). Every tenant-scoped row carries
    /// one.
    WorkspaceId
);
typed_id!(
    /// A project registered in a workspace's `ever-workspace` registry.
    ProjectId
);
typed_id!(
    /// A signed-in browser session.
    SessionId
);

#[cfg(test)]
mod tests {
    use ulid::Ulid;

    use super::{AccountId, WorkspaceId, following, ordered_ulid};

    #[test]
    fn ordered_ulids_sort_in_the_order_they_were_made() {
        let made: Vec<Ulid> = (0..10_000).map(|_| ordered_ulid()).collect();
        assert!(made.is_sorted_by(|a, b| a < b));
    }

    #[test]
    fn an_ordered_ulid_follows_the_last_one_whatever_the_clock_says() {
        let last = Ulid::from_parts(1_000, 7);
        let later = Ulid::from_parts(1_001, 3);
        assert_eq!(following(last, later), later);
        let same_millisecond = Ulid::from_parts(1_000, 3);
        let clock_set_back = Ulid::from_parts(400, 9);
        for fresh in [same_millisecond, clock_set_back] {
            assert_eq!(following(last, fresh), Ulid::from_parts(1_000, 8));
        }
    }

    #[test]
    fn a_used_up_millisecond_continues_in_the_next() {
        let last = Ulid::from_parts(1_000, u128::MAX);
        let fresh = Ulid::from_parts(1_000, 3);
        assert_eq!(following(last, fresh), Ulid::from_parts(1_001, 3));
    }

    #[test]
    fn ids_round_trip_through_their_string_form() {
        let id = WorkspaceId::new();
        let parsed: WorkspaceId = id.to_string().parse().expect("valid ULID");
        assert_eq!(parsed, id);
    }

    #[test]
    fn ids_serialise_as_bare_strings() {
        let id = AccountId::new();
        let json = serde_json::to_value(id).expect("serialises");
        assert_eq!(json, serde_json::Value::String(id.to_string()));
    }

    #[test]
    fn a_malformed_id_is_rejected() {
        assert!("not-a-ulid".parse::<WorkspaceId>().is_err());
    }
}
