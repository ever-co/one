//! The alert state machine (spec 037 / H16 decision 26), one per (rule, label set), free of I/O
//! so it runs under a fake clock in its tests.
//!
//! - `inactive` → `pending` when the condition holds, → `firing` once it has held for the
//!   rule's `for` (at once when `for` is zero);
//! - `pending` → `inactive` when it stops holding first;
//! - `firing` → `resolved` once the clear condition (the resolve threshold when the rule has one,
//!   else the condition no longer holding) has held for `resolve_for`;
//! - more than [`FLAP_LIMIT`] firing/resolved transitions within [`FLAP_WINDOW`] → `flapping`:
//!   one event, then none until no such transition for [`FLAP_QUIET`], when the state shown
//!   becomes the machine's own again (`firing`, else `resolved`).
//!
//! Only transitions into `firing` and into `resolved` count towards flapping: a value hovering
//! around the threshold under a long `for` moves between `inactive` and `pending` without ever
//! notifying anyone.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

/// More firing/resolved transitions than this within [`FLAP_WINDOW`] is flapping.
pub const FLAP_LIMIT: usize = 4;
/// The window transitions are counted over.
pub const FLAP_WINDOW: Duration = Duration::minutes(30);
/// How long a flapping alert must be quiet before its state shows again.
pub const FLAP_QUIET: Duration = Duration::minutes(15);

/// A state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The condition does not hold.
    #[default]
    Inactive,
    /// The condition holds, not yet for `for`.
    Pending,
    /// The condition has held for `for`.
    Firing,
    /// It fired, and has cleared for `resolve_for`.
    Resolved,
    /// It toggles too often to be told about each time.
    Flapping,
}

impl State {
    /// Its name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Pending => "pending",
            Self::Firing => "firing",
            Self::Resolved => "resolved",
            Self::Flapping => "flapping",
        }
    }

    /// The state named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [
            Self::Inactive,
            Self::Pending,
            Self::Firing,
            Self::Resolved,
            Self::Flapping,
        ]
        .into_iter()
        .find(|s| s.as_str() == name)
    }
}

/// What one evaluation read for a label set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// The condition holds.
    pub holds: bool,
    /// The clear condition holds (hysteresis: the resolve threshold, when the rule has one).
    pub clear: bool,
}

impl Reading {
    /// No data: the condition does not hold, and it is clear.
    pub const NONE: Self = Self {
        holds: false,
        clear: true,
    };
}

/// A rule's timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How long the condition holds before firing.
    pub for_: Duration,
    /// How long the clear condition holds before resolving.
    pub resolve_for: Duration,
}

/// What the machine keeps besides the state it shows (stored as `alert_states.memory`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    /// The machine's own state (the one shown, unless flapping).
    #[serde(default)]
    pub own: State,
    /// When `own` began.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub own_since: Option<OffsetDateTime>,
    /// Since when a firing alert's clear condition has held.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub clear_since: Option<OffsetDateTime>,
    /// The firing/resolved transitions of the last [`FLAP_WINDOW`].
    #[serde(default)]
    pub flips: Vec<i64>,
    /// Whether the open firing was told (no silence matched it), so its resolution is told too.
    #[serde(default)]
    pub notified: bool,
}

/// One (rule, label set)'s alert.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Alert {
    /// The state shown.
    pub state: State,
    /// When the shown state began.
    pub since: Option<OffsetDateTime>,
    /// The rest.
    pub memory: Memory,
}

impl Alert {
    /// Feeds one evaluation's reading at `now`; the state shown, when it changed (the event to
    /// emit).
    pub fn step(&mut self, reading: Reading, timing: Timing, now: OffsetDateTime) -> Option<State> {
        let before = self.memory.own;
        let own = next(&mut self.memory, reading, timing, now);
        if own != before {
            self.memory.own = own;
            self.memory.own_since = Some(now);
            if matches!(own, State::Firing | State::Resolved) {
                self.memory.flips.push(now.unix_timestamp());
            }
        }
        let horizon = (now - FLAP_WINDOW).unix_timestamp();
        self.memory.flips.retain(|t| *t > horizon);
        let shown = if self.state == State::Flapping {
            let quiet = self
                .memory
                .flips
                .last()
                .is_none_or(|t| now.unix_timestamp() - t >= FLAP_QUIET.whole_seconds());
            if quiet { settled(own) } else { State::Flapping }
        } else if self.memory.flips.len() > FLAP_LIMIT {
            State::Flapping
        } else {
            own
        };
        if shown == self.state {
            return None;
        }
        self.state = shown;
        self.since = Some(now);
        Some(shown)
    }
}

/// What a flapping alert shows once it is quiet: firing when it fires, else resolved.
const fn settled(own: State) -> State {
    match own {
        State::Firing => State::Firing,
        _ => State::Resolved,
    }
}

/// The machine's own next state.
fn next(memory: &mut Memory, reading: Reading, timing: Timing, now: OffsetDateTime) -> State {
    let held =
        |since: Option<OffsetDateTime>, for_: Duration| since.is_none_or(|s| now - s >= for_);
    match memory.own {
        State::Inactive | State::Resolved | State::Flapping if reading.holds => {
            memory.clear_since = None;
            if timing.for_.is_zero() {
                State::Firing
            } else {
                State::Pending
            }
        }
        State::Pending if reading.holds => {
            if held(memory.own_since, timing.for_) {
                State::Firing
            } else {
                State::Pending
            }
        }
        State::Pending => State::Inactive,
        State::Firing if reading.clear => {
            let since = *memory.clear_since.get_or_insert(now);
            if now - since >= timing.resolve_for {
                memory.clear_since = None;
                State::Resolved
            } else {
                State::Firing
            }
        }
        State::Firing => {
            memory.clear_since = None;
            State::Firing
        }
        own => own,
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    const T0: OffsetDateTime = datetime!(2026-11-29 10:00 UTC);
    const HOLDS: Reading = Reading {
        holds: true,
        clear: false,
    };
    const BETWEEN: Reading = Reading {
        holds: false,
        clear: false,
    };

    fn timing(for_: i64, resolve_for: i64) -> Timing {
        Timing {
            for_: Duration::seconds(for_),
            resolve_for: Duration::seconds(resolve_for),
        }
    }

    /// Feeds `readings` every 30 s from `T0`; the events emitted, with their offset in seconds.
    fn run(alert: &mut Alert, t: Timing, readings: &[Reading]) -> Vec<(i64, State)> {
        readings
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                let at = 30 * i64::try_from(i).unwrap();
                alert
                    .step(*r, t, T0 + Duration::seconds(at))
                    .map(|s| (at, s))
            })
            .collect()
    }

    #[test]
    fn it_pends_then_fires_after_for_and_resolves_after_resolve_for() {
        let mut alert = Alert::default();
        let mut readings = vec![HOLDS; 11];
        readings.extend([Reading::NONE; 4]);
        let events = run(&mut alert, timing(300, 60), &readings);
        assert_eq!(
            events,
            [
                (0, State::Pending),
                (300, State::Firing),
                (390, State::Resolved)
            ]
        );
        assert_eq!(alert.state, State::Resolved);
        assert_eq!(alert.since, Some(T0 + Duration::seconds(390)));
    }

    #[test]
    fn a_pending_alert_that_stops_holding_goes_back_to_inactive() {
        let mut alert = Alert::default();
        let events = run(
            &mut alert,
            timing(300, 60),
            &[HOLDS, HOLDS, Reading::NONE, HOLDS],
        );
        assert_eq!(
            events,
            [
                (0, State::Pending),
                (60, State::Inactive),
                (90, State::Pending)
            ]
        );
    }

    #[test]
    fn without_for_it_fires_at_once() {
        let mut alert = Alert::default();
        let events = run(&mut alert, timing(0, 0), &[HOLDS, Reading::NONE]);
        assert_eq!(events, [(0, State::Firing), (30, State::Resolved)]);
    }

    #[test]
    fn hysteresis_keeps_it_firing_between_the_two_thresholds() {
        let mut alert = Alert::default();
        // Fires, then sits below the threshold but above the resolve threshold for 5 minutes.
        let mut readings = vec![HOLDS];
        readings.extend([BETWEEN; 10]);
        readings.extend([Reading::NONE; 3]);
        let events = run(&mut alert, timing(0, 60), &readings);
        assert_eq!(events, [(0, State::Firing), (390, State::Resolved)]);
    }

    #[test]
    fn a_clear_interrupted_by_the_condition_starts_over() {
        let mut alert = Alert::default();
        let events = run(
            &mut alert,
            timing(0, 60),
            &[
                HOLDS,
                Reading::NONE,
                HOLDS,
                Reading::NONE,
                Reading::NONE,
                Reading::NONE,
            ],
        );
        // The first clear (30 s) is cut short; the second holds for 60 s at 150 s.
        assert_eq!(events, [(0, State::Firing), (150, State::Resolved)]);
    }

    #[test]
    fn toggling_flaps_once_then_shows_its_state_after_quiet() {
        let mut alert = Alert::default();
        let t = timing(0, 0);
        // firing, resolved ×3, then firing: the fifth firing/resolved transition flaps.
        let toggles = [HOLDS, Reading::NONE, HOLDS, Reading::NONE, HOLDS];
        let events = run(&mut alert, t, &toggles);
        assert_eq!(
            events,
            [
                (0, State::Firing),
                (30, State::Resolved),
                (60, State::Firing),
                (90, State::Resolved),
                (120, State::Flapping)
            ]
        );
        // More toggles say nothing.
        for (i, r) in [Reading::NONE, HOLDS, Reading::NONE]
            .into_iter()
            .enumerate()
        {
            let at = T0 + Duration::seconds(150 + 30 * i64::try_from(i).unwrap());
            assert_eq!(alert.step(r, t, at), None);
        }
        // Quiet (no flip) for 15 minutes after the last one (210 s): resolved shows again.
        let last = T0 + Duration::seconds(210);
        assert_eq!(
            alert.step(Reading::NONE, t, last + Duration::minutes(14)),
            None
        );
        assert_eq!(
            alert.step(Reading::NONE, t, last + Duration::minutes(15)),
            Some(State::Resolved)
        );
        assert_eq!(alert.state, State::Resolved);
    }

    #[test]
    fn hovering_in_pending_never_flaps() {
        let mut alert = Alert::default();
        let readings: Vec<Reading> = (0..20)
            .map(|i| if i % 2 == 0 { HOLDS } else { Reading::NONE })
            .collect();
        let events = run(&mut alert, timing(300, 60), &readings);
        assert!(
            events
                .iter()
                .all(|(_, s)| matches!(s, State::Pending | State::Inactive))
        );
        assert_eq!(events.len(), 20);
    }

    #[test]
    fn memory_and_states_read_back() {
        let mut alert = Alert::default();
        run(&mut alert, timing(0, 60), &[HOLDS]);
        let text = serde_json::to_value(&alert.memory).unwrap();
        let back: Memory = serde_json::from_value(text).unwrap();
        assert_eq!(back, alert.memory);
        assert_eq!(
            serde_json::from_value::<Memory>(serde_json::json!({})).unwrap(),
            Memory::default()
        );
        for s in ["inactive", "pending", "firing", "resolved", "flapping"] {
            assert_eq!(State::parse(s).unwrap().as_str(), s);
        }
    }
}
