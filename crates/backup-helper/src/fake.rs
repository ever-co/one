//! The dump without a database (constitution I): every stream is a fixed SQL text that names its
//! database, packed, encrypted and uploaded exactly as a real dump is. `deploy-fake` runs it for a
//! system run of `ever-backup-helper dump`, so an e2e drives a backup end to end.
//!
//! A plan whose host starts with [`REFUSE_LOGIN`] (a database of that name) fails as a refused
//! login whose message repeats the password, as a careless client might: One must redact the run's
//! output itself, and this result is **not** redacted here.

use std::io::Cursor;
use std::time::Duration;

use crate::dump::{Source, pack};
use crate::plan::parse_for;
use crate::upload::HttpSink;

/// The host (its first label) that makes the fake dump fail with the password in its message.
pub const REFUSE_LOGIN: &str = "refuse-login";

/// The engines whose plans the fake dump reads: Postgres's, and the fake engine's (a `fake`
/// database is what an e2e places on the fake target).
pub const ENGINES: &[&str] = &["postgres", "fake"];

/// The SQL a fake stream holds.
#[must_use]
pub fn sql(stream: &str) -> String {
    format!(
        "-- the fake dump of `{stream}`\nCREATE TABLE fake_rows (id int);\nINSERT INTO fake_rows VALUES (1), (2), (3);\n"
    )
}

/// The fake dump of the standard input's text: the figures as one JSON line, or the failure as
/// the client printed it.
///
/// # Errors
/// The input; [`REFUSE_LOGIN`]; the archive; an upload.
pub fn dump(stdin: &str) -> Result<String, String> {
    let input = parse_for(stdin, ENGINES)?;
    let plan = &input.plan;
    if plan.host.split('.').next() == Some(REFUSE_LOGIN) {
        return Err(format!(
            "pg_dump: error: connection to server at \"{}\" failed: FATAL: password authentication failed for user \"{}\" (tried \"{}\")",
            plan.host,
            plan.user,
            input.password.as_deref().unwrap_or("")
        ));
    }
    let sink = HttpSink::new(Duration::from_secs(60))?;
    let outcome = pack(plan, sink, |name, _last| {
        Ok(Source {
            reader: Box::new(Cursor::new(sql(name).into_bytes())),
            done: Box::new(|| Ok(())),
        })
    })?;
    serde_json::to_string(&outcome).map_err(|e| e.to_string())
}
