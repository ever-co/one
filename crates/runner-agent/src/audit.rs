//! The host-side audit file (spec 025 / H04): one JSON line before and one after every command the
//! agent runs, and one for every refusal, with the request's provenance (the principal One echoed,
//! the command's id and key). Append-only, in the agent's state directory (`audit.log`, 0600); a
//! person on the host can read what was done and by whom without asking One.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ever_one_node_proto::command::Command;
use serde_json::json;

/// The audit file; without a state directory nothing is written.
#[derive(Debug, Default)]
pub struct Audit {
    path: Option<PathBuf>,
    lock: Mutex<()>,
}

/// A line's phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The command is about to run.
    Before,
    /// It ran; the line names its outcome.
    After,
    /// It was refused without running.
    Refused,
}

impl Phase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
            Self::Refused => "refused",
        }
    }
}

impl Audit {
    /// The audit file under `state_dir`.
    #[must_use]
    pub fn at(state_dir: Option<&std::path::Path>) -> Self {
        Self {
            path: state_dir.map(|d| d.join("audit.log")),
            lock: Mutex::new(()),
        }
    }

    /// Appends one line. A failure is logged, never fatal: the command's own outcome stands.
    pub fn record(&self, phase: Phase, command: &Command, outcome: Option<&str>) {
        let Some(path) = &self.path else {
            return;
        };
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let line = json!({
            "at_ms": at_ms,
            "phase": phase.as_str(),
            "id": command.id,
            "key": command.key,
            "command": command.name,
            "principal": command.principal,
            "plan": command.plan,
            "outcome": outcome,
        });
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let written = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options.open(path)?;
            writeln!(file, "{line}")
        })();
        if let Err(e) = written {
            tracing::warn!(error = %e, "audit: a line could not be written");
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::command::Command;
    use serde_json::{Value, json};

    use super::{Audit, Phase};

    #[test]
    fn every_line_names_the_command_and_who_asked_and_payloads_stay_out() {
        let dir = std::env::temp_dir().join(format!("ever-one-audit-{}", ulid::Ulid::new()));
        let audit = Audit::at(Some(&dir));
        let command = Command {
            id: "cmd_1".into(),
            key: "k1".into(),
            name: "apply".into(),
            payload: json!({ "env": { "PASSWORD": "planted-value" } }),
            expires_at_ms: None,
            principal: Some("acc_42".into()),
            plan: None,
            sig: None,
        };
        audit.record(Phase::Before, &command, None);
        audit.record(Phase::After, &command, Some("ok"));
        audit.record(Phase::Refused, &command, Some("forbidden"));
        let text = std::fs::read_to_string(dir.join("audit.log")).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["phase"], "before");
        assert_eq!(lines[1]["outcome"], "ok");
        assert_eq!(lines[2]["phase"], "refused");
        assert!(
            lines
                .iter()
                .all(|l| l["principal"] == "acc_42" && l["command"] == "apply")
        );
        assert!(
            !text.contains("planted-value"),
            "a payload never reaches the audit file"
        );
        // Known-good control: the value is in the command the audit saw.
        assert!(command.payload.to_string().contains("planted-value"));
        // Without a state directory nothing is written and nothing fails.
        Audit::at(None).record(Phase::Before, &command, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
