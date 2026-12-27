//! Certificates a node's edge obtained, kept by One (spec 027 / H06 decision 10a, A-H06-12), so a
//! replaced node, another replica's node, or a reinstalled one serves a host's certificate again
//! without a new ACME order.
//!
//! Both directions go through the node's own link as **asks** (spec 025), never as a
//! command: a command's payload never carries a secret, and an ask's answer travels on the
//! asking node's link only and is never kept.
//!
//! - [`KEEP`]: the node hands One a certificate its provider obtained (after issuance and after
//!   each renewal). One keeps it, key sealed, when the host is one a resource on that node
//!   answers.
//! - [`FETCH`]: the node asks for the kept certificates of the hosts it serves that last longer
//!   than what it holds (a replaced node holds nothing; a renewal on another node lasts longer).

use serde::{Deserialize, Serialize};

use crate::IssuedCertificate;

/// The ask that hands One a certificate the node obtained ([`IssuedCertificate`] as payload,
/// [`Kept`] as answer).
pub const KEEP: &str = "edge.certificate";

/// The ask for kept certificates ([`Fetch`] as payload, [`Fetched`] as answer).
pub const FETCH: &str = "edge.certificates";

/// [`KEEP`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    /// `false` when One keeps a certificate for the host that lasts as long or longer.
    pub kept: bool,
}

/// A host the node serves and when the certificate it holds for it stops being valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// The host.
    pub host: String,
    /// The certificate's end (Unix seconds); `None` when the node holds none.
    #[serde(default)]
    pub not_after: Option<i64>,
}

/// [`FETCH`]'s payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetch {
    /// The hosts asked for.
    pub hosts: Vec<Held>,
}

/// [`FETCH`]'s answer: the kept certificates that last longer than what the node holds, for the
/// hosts a resource on the node answers (others are left out without a word).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetched {
    /// The certificates.
    pub certificates: Vec<IssuedCertificate>,
}

/// A certificate One keeps for a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptCertificate {
    /// The certificate (its key opened).
    pub certificate: IssuedCertificate,
    /// When it stops being valid (Unix seconds).
    pub not_after: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_without_expiries_reads_as_holding_nothing() {
        let fetch: Fetch =
            serde_json::from_value(serde_json::json!({ "hosts": [{ "host": "a.test" }] })).unwrap();
        assert_eq!(fetch.hosts[0].not_after, None);
    }

    #[test]
    fn a_kept_certificates_key_never_shows_in_debug() {
        let kept = KeptCertificate {
            certificate: IssuedCertificate {
                host: "a.test".into(),
                chain_pem: "chain".into(),
                key_pem: "-----BEGIN PRIVATE KEY-----".into(),
            },
            not_after: 1,
        };
        assert!(!format!("{kept:?}").contains("PRIVATE"));
    }
}
