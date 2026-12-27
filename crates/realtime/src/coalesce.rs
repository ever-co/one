//! Coalescing — latest state wins, within one flush.
//!
//! Some event types carry *current state* (a usage meter, a presence count, a deployment's build
//! progress): only the newest value matters, and sending forty intermediate ticks a second is pure
//! cost. Others record *facts* (a member joined, a deployment was promoted) that a reader may be
//! counting, and must never be merged. A [`CoalescePolicy`] names the first kind; everything else
//! passes through untouched.
//!
//! The newest value keeps the **oldest** value's slot, so order across types is preserved and a
//! list never reorders under the reader's pointer.

use std::collections::HashMap;
use std::sync::Arc;

use ever_one_core::Event;

use crate::hub::Delivery;

/// Which event types may be collapsed to their latest value.
#[derive(Debug, Clone, Default)]
pub struct CoalescePolicy {
    collapsible: Vec<String>,
}

impl CoalescePolicy {
    /// A policy that collapses nothing.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Marks an event type as carrying current state rather than a record of a fact.
    #[must_use]
    pub fn collapsing(mut self, event_type: impl Into<String>) -> Self {
        self.collapsible.push(event_type.into());
        self
    }

    /// Folds in the gauge types every plugin declared.
    #[must_use]
    pub fn with_types<'a>(mut self, types: impl IntoIterator<Item = &'a str>) -> Self {
        for t in types {
            self = self.collapsing(t);
        }
        self
    }

    /// Whether this type may be collapsed.
    #[must_use]
    pub fn is_collapsible(&self, event_type: &str) -> bool {
        self.collapsible.iter().any(|t| t == event_type)
    }

    /// Whether this policy collapses nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.collapsible.is_empty()
    }
}

/// Collapses a batch of deliveries per (topic, type) for collapsible types.
#[must_use]
pub fn coalesce(batch: Vec<Delivery>, policy: &CoalescePolicy) -> Vec<Delivery> {
    if policy.is_empty() {
        return batch;
    }
    let mut out: Vec<Delivery> = Vec::with_capacity(batch.len());
    let mut slots: HashMap<(String, String), usize> = HashMap::new();
    for delivery in batch {
        let Delivery::Event(ref event) = delivery else {
            out.push(delivery);
            continue;
        };
        if !policy.is_collapsible(&event.event_type) {
            out.push(delivery);
            continue;
        }
        let key = (event.topic.clone(), event.event_type.clone());
        if let Some(&index) = slots.get(&key) {
            out[index] = delivery;
        } else {
            slots.insert(key, out.len());
            out.push(delivery);
        }
    }
    out
}

/// Convenience for a batch of bare events.
#[must_use]
pub fn coalesce_events(events: Vec<Arc<Event>>, policy: &CoalescePolicy) -> Vec<Arc<Event>> {
    coalesce(events.into_iter().map(Delivery::Event).collect(), policy)
        .into_iter()
        .filter_map(|d| match d {
            Delivery::Event(e) => Some(e),
            Delivery::Lagged { .. } => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_core::Event;
    use serde_json::json;
    use time::macros::datetime;
    use ulid::Ulid;

    use super::{CoalescePolicy, coalesce_events};

    fn ev(topic: &str, event_type: &str, seq: u64) -> Arc<Event> {
        Arc::new(Event::new(
            Ulid::new(),
            seq,
            topic,
            event_type,
            datetime!(2026-10-20 12:00 UTC),
            json!({ "seq": seq }),
        ))
    }

    fn policy() -> CoalescePolicy {
        CoalescePolicy::none().collapsing("usage.meter_changed")
    }

    #[test]
    fn a_burst_of_gauge_ticks_becomes_its_latest_value() {
        let batch = (1..=40)
            .map(|s| ev("ws:a", "usage.meter_changed", s))
            .collect();
        let out = coalesce_events(batch, &policy());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].seq, 40);
    }

    /// Known-bad control: facts are never merged.
    #[test]
    fn facts_are_never_collapsed() {
        let batch = (1..=5).map(|s| ev("ws:a", "member.joined", s)).collect();
        assert_eq!(coalesce_events(batch, &policy()).len(), 5);
    }

    #[test]
    fn the_newest_value_keeps_the_oldest_slot() {
        let batch = vec![
            ev("ws:a", "usage.meter_changed", 1),
            ev("ws:a", "member.joined", 2),
            ev("ws:a", "usage.meter_changed", 3),
        ];
        let out = coalesce_events(batch, &policy());
        assert_eq!(out.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 2]);
    }

    #[test]
    fn topics_collapse_independently() {
        let batch = vec![
            ev("ws:a", "usage.meter_changed", 1),
            ev("ws:b", "usage.meter_changed", 2),
            ev("ws:a", "usage.meter_changed", 3),
        ];
        assert_eq!(coalesce_events(batch, &policy()).len(), 2);
    }
}
