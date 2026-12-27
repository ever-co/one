//! `ever-backup-helper` — runs inside an H19 system run on the node (spec 036 / H15 decisions
//! 11-12), mounted read-only from the agent's tools.
//!
//! `ever-backup-helper dump` reads a password line and the plan on its standard input, runs the
//! engine's own dump clients (the source's image has them, so versions match), packs and
//! encrypts their output on the way and `PUT`s only ciphertext parts to the plan's presigned
//! URLs. It prints the figures as one JSON line on standard output; a failure is one line on
//! standard error, with the password never in it.

use std::io::{Read as _, Write as _};
use std::process::ExitCode;

/// One line on standard error (a failure: never the password).
fn say_err(line: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// The figures, one line on standard output.
fn say_out(line: &str) {
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() != Some("dump") {
        say_err(
            "usage: ever-backup-helper dump   (a password line, then the plan, on standard input)",
        );
        return ExitCode::from(2);
    }
    let mut stdin = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut stdin) {
        say_err(format!("reading standard input: {e}"));
        return ExitCode::from(2);
    }
    match ever_one_backup_helper::dump_stdin(&stdin) {
        Ok(line) => {
            say_out(&line);
            ExitCode::SUCCESS
        }
        Err(e) => {
            say_err(e);
            ExitCode::FAILURE
        }
    }
}
