//! Node identity on the link (spec 025 / H04 decisions 8, 8a, 14).
//!
//! - **The node's identity**: a certificate from the installation's node CA, whose URI SAN is
//!   `spiffe://<installation>/node/<server id>` (one installation per host). In `hello` the agent
//!   presents it with a **proof**: an ECDSA P-256 signature, by the certificate's key, over
//!   [`hello_message`] — the server, the boot id and the moment, so a proof cannot be replayed on
//!   another server or long after.
//! - **One's identity to the node**: an Ed25519 key, pinned by the agent at enrolment. Every
//!   command carries a signature over [`command_message`]; an agent that has pinned the key runs
//!   no command without a valid one (decision 14, A-H04-8).
//!
//! Both messages are canonical byte strings defined here once, so the two ends cannot disagree.

use crate::command::Command;

/// The longest a `hello` proof may be old (or early, for a fast clock).
pub const PROOF_WINDOW_MS: u64 = 120_000;

/// A node certificate lives this long (decision 8); it is renewed at two thirds of it.
pub const CERT_TTL_DAYS: u32 = 30;

/// The URI SAN of a node certificate.
#[must_use]
pub fn node_spiffe_id(installation: &str, server: &str) -> String {
    format!("spiffe://{installation}/node/{server}")
}

/// The installation and the server a node SAN names.
#[must_use]
pub fn parse_node_spiffe(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("spiffe://")?;
    let (domain, path) = rest.split_once('/')?;
    let server = path.strip_prefix("node/")?;
    let fine = |s: &str| {
        !s.is_empty()
            && s.len() <= 253
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
    };
    (fine(domain) && fine(server) && !server.contains('/'))
        .then(|| (domain.to_owned(), server.to_owned()))
}

/// What the agent signs in `hello`.
#[must_use]
pub fn hello_message(server: &str, boot: &str, at_ms: u64) -> Vec<u8> {
    format!("ever-node-hello/v1\n{server}\n{boot}\n{at_ms}\n").into_bytes()
}

/// What One signs for a command to `server`. The payload is signed as its canonical JSON (keys
/// sorted, as `serde_json` writes a `Value`), so a re-encoding on the way cannot change it.
#[must_use]
pub fn command_message(server: &str, command: &Command) -> Vec<u8> {
    let payload = serde_json::to_string(&command.payload).unwrap_or_default();
    format!(
        "ever-node-command/v1\n{server}\n{}\n{}\n{}\n{}\n{}\n{}\n{payload}",
        command.id,
        command.key,
        command.name,
        command
            .expires_at_ms
            .map_or_else(String::new, |e| e.to_string()),
        command.principal.as_deref().unwrap_or(""),
        command.plan.as_deref().unwrap_or(""),
    )
    .into_bytes()
}
