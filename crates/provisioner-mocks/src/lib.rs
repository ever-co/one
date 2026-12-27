//! `ever-one-provisioner-mocks` — in-memory doubles of the two machine backends' APIs (spec 015
//! decision 16): the **Hetzner Cloud API v1** ([`hcloud::HcloudMock`]) and the **Proxmox VE API**
//! ([`pve::PveMock`], over TLS with a self-signed certificate whose fingerprint the backend pins),
//! and an **S3-compatible object store** ([`s3::S3Mock`], spec 019) for the archive exports.
//!
//! They serve the subset of each API the provisioner backends call, in the real shapes and error
//! bodies: actions / tasks that finish after a configurable number of polls, label selectors,
//! protection, quotas, a guest agent that records `file-write`s, and injected faults (rate limits,
//! 5xx, locks, capacity). Constitution I wants a fake beside every provider: these are the
//! `provisioner-hetzner` / `provisioner-proxmox` seam's. They never create anything anywhere.
//!
//! Embedded: `HcloudMock::spawn(HcloudConfig::default())` / `PveMock::spawn(PveConfig::default())`
//! → a base URL; standalone: the `ever-one-provisioner-mocks` binary.

#![allow(
    clippy::result_large_err,
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    clippy::missing_fields_in_debug,
    reason = "a test double: handlers answer axum responses as errors and build JSON from owned values"
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod hcloud;
pub mod pve;
pub mod s3;

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

pub use hcloud::{HcloudConfig, HcloudMock};
pub use pve::{PveConfig, PveMock};
pub use s3::{ObjectVersion, S3Config, S3Mock};

/// An error a mock answers instead of handling a request, `times` times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// Only for this method (`GET`, `POST`, …); `None` = any.
    pub method: Option<String>,
    /// Only for paths containing this.
    pub path_contains: String,
    /// The HTTP status.
    pub status: u16,
    /// The provider's error code (Hetzner `error.code`; Proxmox: part of the message).
    pub code: String,
    /// The message.
    pub message: String,
    /// How many requests it answers.
    pub times: u32,
    /// `RateLimit-Reset` / `Retry-After` seconds, for 429s.
    pub retry_after: Option<u64>,
}

impl Fault {
    /// A fault for `times` requests whose path contains `path`.
    #[must_use]
    pub fn on(path: &str, status: u16, code: &str, times: u32) -> Self {
        Self {
            method: None,
            path_contains: path.to_owned(),
            status,
            code: code.to_owned(),
            message: format!("injected {code}"),
            times,
            retry_after: None,
        }
    }

    /// Only for one method.
    #[must_use]
    pub fn method(mut self, method: &str) -> Self {
        self.method = Some(method.to_owned());
        self
    }

    /// With a reset header.
    #[must_use]
    pub const fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The fault for a request, consuming one use.
pub(crate) fn take_fault(faults: &Mutex<Vec<Fault>>, method: &str, path: &str) -> Option<Fault> {
    let mut faults = lock(faults);
    let i = faults.iter().position(|f| {
        f.times > 0
            && path.contains(&f.path_contains)
            && f.method
                .as_deref()
                .is_none_or(|m| m.eq_ignore_ascii_case(method))
    })?;
    faults[i].times -= 1;
    let fault = faults[i].clone();
    if faults[i].times == 0 {
        faults.remove(i);
    }
    Some(fault)
}

/// Labels as the APIs carry them.
pub type Labels = BTreeMap<String, String>;

/// Whether `labels` match a Kubernetes-style selector (`k=v`, `k==v`, `k!=v`, `k`, `!k`; comma-joined).
#[must_use]
pub fn selector_matches(selector: &str, labels: &Labels) -> bool {
    selector
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .all(|term| {
            if let Some((k, v)) = term.split_once("!=") {
                labels.get(k.trim()).is_none_or(|have| have != v.trim())
            } else if let Some((k, v)) = term.split_once("==").or_else(|| term.split_once('=')) {
                labels.get(k.trim()).is_some_and(|have| have == v.trim())
            } else if let Some(k) = term.strip_prefix('!') {
                !labels.contains_key(k.trim())
            } else {
                labels.contains_key(term)
            }
        })
}

pub(crate) fn labels_of(value: Option<&Value>) -> Labels {
    value
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{Labels, selector_matches};

    #[test]
    fn selectors_follow_kubernetes_semantics() {
        let l: Labels = [
            ("a".to_owned(), "1".to_owned()),
            ("b".to_owned(), "x".to_owned()),
        ]
        .into_iter()
        .collect();
        assert!(selector_matches("a=1", &l));
        assert!(selector_matches("a==1,b", &l));
        assert!(selector_matches("c!=2", &l), "absent satisfies !=");
        assert!(!selector_matches("b!=x", &l));
        assert!(selector_matches("!c", &l));
        assert!(!selector_matches("a=2", &l));
        assert!(selector_matches("", &l));
    }
}
