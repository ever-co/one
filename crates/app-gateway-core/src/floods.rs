//! Limits per address, in the memory of one copy of the program (decision 45). The counters that
//! protect an account are steps in the store and belong to the sources.

use std::collections::HashMap;
use std::net::IpAddr;

use crate::Core;
use crate::flow::{Flow, Go};
use crate::io::{Head, Millis};
use crate::pages::Code;

const WINDOW: Millis = 60_000;
const MOST: usize = 20_000;

/// What is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Counted {
    /// Coming back from the home with a code. Guessing one is hopeless; this keeps the store free.
    Handoff,
    /// Trying a first-administrator invitation.
    Claim,
    /// First-administrator code redemption.
    Recovery,
}

impl Counted {
    pub(crate) const fn a_minute(self) -> u32 {
        match self {
            Self::Handoff => 30,
            Self::Claim | Self::Recovery => 10,
        }
    }
}

impl Core {
    /// Counts this event and stops it above the limit. The table of the gateway's own addresses is what calls
    /// it, before anything is asked of the store; the rules run several times, and the event counts once.
    pub(crate) fn count(&mut self, flow: &Flow, head: &Head, what: Counted) -> Go<()> {
        let caller = self.caller(head);
        if flow.counted.replace(true) || self.floods.passes(what, caller, flow.now) {
            Ok(())
        } else {
            Err(Code::RateLimited.into())
        }
    }
}

#[derive(Default)]
pub(crate) struct Floods(HashMap<(Counted, Option<IpAddr>), (Millis, u32)>);

impl Floods {
    /// Counts one and says whether it is still within the limit. Callers without an address share one
    /// count.
    fn passes(&mut self, what: Counted, from: Option<IpAddr>, now: Millis) -> bool {
        if self.0.len() >= MOST {
            self.0
                .retain(|_, (since, _)| now.saturating_sub(*since) < WINDOW);
            if self.0.len() >= MOST {
                self.0.clear();
            }
        }
        let (since, count) = self
            .0
            .entry((what, from.map(household)))
            .or_insert((now, 0));
        if now.saturating_sub(*since) >= WINDOW {
            (*since, *count) = (now, 0);
        }
        *count = count.saturating_add(1);
        *count <= what.a_minute()
    }
}

/// One connection at home has a whole /64 of addresses of the new kind.
fn household(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            IpAddr::from([a, b, c, d, 0, 0, 0, 0])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_has_its_number_and_the_next_one_starts_anew() {
        let mut floods = Floods::default();
        let from = |text: &str| Some(text.parse().unwrap());
        let mut tries = |from, now| {
            (0..31)
                .filter(|_| floods.passes(Counted::Handoff, from, now))
                .count()
        };
        assert_eq!(tries(from("203.0.113.7"), 1_000), 30);
        assert_eq!(
            tries(from("203.0.113.8"), 1_000),
            30,
            "another address has its own"
        );
        assert_eq!(tries(from("2001:db8::1"), 1_000), 30);
        assert_eq!(
            tries(from("2001:db8::ffff:1"), 1_000),
            0,
            "the same household"
        );
        assert_eq!(tries(from("203.0.113.7"), 60_999), 0);
        assert_eq!(tries(from("203.0.113.7"), 61_000), 30);
        assert_eq!(tries(None, 1_000), 30);
    }
}
