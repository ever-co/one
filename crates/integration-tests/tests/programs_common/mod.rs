//! Shared pieces of the engine's tests: a fake external target that counts effects by
//! idempotency key, and readers for the outbox and the timeline.

#![allow(dead_code, reason = "each test file uses a different part")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use ever_one_db::PgPool;
use ever_one_programs::ProgramId;
use sqlx::Row as _;

/// A target that records every call and de-duplicates effects by idempotency key, as a provider
/// or an agent does (spec 023 decision 3).
#[derive(Default)]
pub(crate) struct Fake {
    calls: Mutex<Vec<(String, String)>>,
}

impl Fake {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// One call: `(idempotency key, label)`.
    pub(crate) fn apply(&self, key: &str, label: &str) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((key.to_owned(), label.to_owned()));
    }

    /// Raw calls per label (retries included).
    pub(crate) fn calls(&self, label: &str) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, l)| l == label)
            .count()
    }

    /// Effects (distinct keys) per label.
    pub(crate) fn effects(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (key, label) in self
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            out.entry(label.clone()).or_default().insert(key.clone());
        }
        out
    }

    /// Effects whose key belongs to `program`.
    pub(crate) fn effects_of(&self, program: &ProgramId) -> BTreeMap<String, usize> {
        self.effects()
            .into_iter()
            .map(|(label, keys)| {
                let n = keys
                    .iter()
                    .filter(|k| k.starts_with(&format!("{program}:")))
                    .count();
                (label, n)
            })
            .filter(|(_, n)| *n > 0)
            .collect()
    }
}

/// The outbox events of a program, as `(type, data)`, oldest first.
pub(crate) async fn outbox(pool: &PgPool, id: &ProgramId) -> Vec<(String, serde_json::Value)> {
    sqlx::query(
        "SELECT event_type, data FROM one_outbox WHERE data->>'id' = $1 ORDER BY created_at, seq",
    )
    .bind(id.as_str())
    .fetch_all(pool)
    .await
    .expect("outbox")
    .iter()
    .map(|r| (r.get("event_type"), r.get("data")))
    .collect()
}

/// How many outbox events of `event_type` a program has.
pub(crate) async fn count(pool: &PgPool, id: &ProgramId, event_type: &str) -> usize {
    outbox(pool, id)
        .await
        .iter()
        .filter(|(t, _)| t == event_type)
        .count()
}
