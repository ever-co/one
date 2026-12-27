//! `ever-one-backup-helper` — a database's dump on the node (spec 036 / H15 decisions 11-12):
//! the library behind the `ever-backup-helper` binary, which runs inside an H19 system
//! run with the agent's tools mounted read-only.
//!
//! - [`plan`]: what the standard input holds — a password line, then the plan.
//! - [`dump`]: the engine's own clients streamed into the archive, packed and encrypted on the
//!   way; the password only in a private `pgpass` file ([`pgpass`]).
//! - [`upload`]: the ciphertext `PUT` part by part to the plan's presigned URLs.
//! - [`fake`]: the same dump with fixed SQL instead of a database, for `deploy-fake`'s system
//!   runs and the tests.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod dump;
pub mod fake;
pub mod pgpass;
pub mod plan;
pub mod upload;

use std::time::Duration;

/// How long one part's `PUT` may take.
pub const PART_TIMEOUT: Duration = Duration::from_mins(30);

/// Runs a real dump from the standard input's text: the figures as one JSON line, or why not
/// (the password redacted from it, whatever a client printed).
///
/// # Errors
/// The input, the password file, a client, the archive, an upload.
pub fn dump_stdin(stdin: &str) -> Result<String, String> {
    let input = plan::parse(stdin)?;
    let values: Vec<&str> = input.password.as_deref().into_iter().collect();
    let run = || {
        let sink = upload::HttpSink::new(PART_TIMEOUT)?;
        let outcome = dump::run(&input, sink)?;
        serde_json::to_string(&outcome).map_err(|e| e.to_string())
    };
    run().map_err(|e| ever_one_op_secrets::kept(&e, false, &values))
}

#[cfg(test)]
mod tests;
