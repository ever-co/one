//! The job events in the notification catalogue (spec 040 / H19 decision 25; spec 038 / H17's
//! `jobs` category): `job.failed`, `job.missed`, `job.recovered`, `job.succeeded` and
//! `job.disabled`
//! ([`crate::outcome`] sends them). They are declared into the `NotifyEvents` slot when the server
//! has one; this plugin talks to the `notify` contract only.
//!
//! - **Who is told.** Whoever a team's rule sends them to: a rule naming these events or the
//!   `jobs` category. No default rule takes them (`default_on: false`). Only members who hold
//!   `jobs:read` receive them in their inbox or by email.
//! - **Repeats.** A job's failures are one condition per job: `job.recovered` resolves it. Its
//!   misses are one condition per job too, with nothing that resolves them.
//! - **What a notice carries**: the job's name, the run's status, exit code, occurrence and
//!   attempt, and how many runs failed in a row; never a variable or the run's output. No console
//!   link yet: the resource's Jobs tab comes with the surfaces.

use ever_one_notify_api::{EventSpec, NotifyEvents, Severity, SpecError};

/// The catalogue's category.
const CATEGORY: &str = "jobs";
/// What a member needs to receive any of them.
const READ: Option<&str> = Some("jobs:read");

/// What a notice may carry, from the event's data.
const FIELDS: &[(&str, &str)] = &[
    ("job", "Job"),
    ("job_id", "Job ID"),
    ("run_id", "Run"),
    ("status", "Status"),
    ("exit_code", "Exit code"),
    ("occurrence", "Occurrence"),
    ("attempt", "Attempt"),
    ("consecutive_failures", "Failed in a row"),
];

const fn spec(
    event_type: &'static str,
    severity: Severity,
    title: &'static str,
    resolved_by: Option<&'static str>,
) -> EventSpec {
    EventSpec {
        event_type,
        category: CATEGORY,
        default_severity: severity,
        production_severity: None,
        severity_field: None,
        title,
        summary: "",
        link: None,
        fields: FIELDS,
        default_on: false,
        resolved_by,
        dedupe_by: &["job_id"],
        quiet_when: None,
        read_permission: READ,
    }
}

/// The declarations, by event type.
pub(crate) const EVENTS: [EventSpec; 5] = [
    spec(
        "job.failed",
        Severity::Warning,
        "Job {job} failed",
        Some("job.recovered"),
    ),
    spec(
        "job.missed",
        Severity::Warning,
        "Job {job} did not run at {occurrence}",
        None,
    ),
    spec(
        "job.recovered",
        Severity::Success,
        "Job {job} succeeded again",
        None,
    ),
    spec(
        "job.succeeded",
        Severity::Success,
        "Job {job} succeeded",
        None,
    ),
    spec(
        "job.disabled",
        Severity::Critical,
        "Job {job} was suspended after {consecutive_failures} failures in a row",
        None,
    ),
];

/// Declares them.
///
/// # Errors
/// A declaration whose templates name a field it does not allow.
pub(crate) fn declare(events: &NotifyEvents) -> Result<(), SpecError> {
    for spec in EVENTS {
        events.register(spec)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use ever_one_notify_api::{EventFacts, Notice, NotifyEvents, RenderCx};
    use serde_json::json;
    use time::OffsetDateTime;

    use super::{EVENTS, declare};
    use crate::outcome;

    /// Every event `outcome` sends is declared, in the `jobs` category, readable with
    /// `jobs:read`; a notice carries the job's name and the run's facts and nothing the event's
    /// data has besides (its project, environment and resource are the notice's subject).
    #[test]
    fn every_job_event_is_declared_and_a_notice_carries_only_what_it_allows() {
        let events = NotifyEvents::new();
        declare(&events).unwrap();
        let mut declared: Vec<&str> = EVENTS.iter().map(|s| s.event_type).collect();
        declared.sort_unstable();
        let mut sent = outcome::EVENTS.to_vec();
        sent.sort_unstable();
        assert_eq!(declared, sent);
        for spec in &EVENTS {
            assert_eq!(
                (spec.category, spec.read_permission),
                ("jobs", Some("jobs:read"))
            );
            for (field, _) in spec.fields {
                assert!(outcome::EVENT_FIELDS.contains(field), "{field}");
            }
        }
        let data = json!({
            "workspace_id": "ws_1", "project_id": "prj_1", "environment_id": "env_1",
            "resource_id": "res_1", "job_id": "job_1", "job": "nightly", "run_id": "jrn_1",
            "occurrence": "2027-01-01T02:00:00Z", "attempt": 1, "status": "failed",
            "exit_code": 3, "reason": "failed", "consecutive_failures": 2,
        });
        let spec = events.get("job.failed").unwrap();
        let notice = Notice::from_event(
            &spec,
            None,
            EventFacts {
                event_id: "evt_1",
                event_type: "job.failed",
                data: &data,
                workspace: "ws_1",
                occurred_at: OffsetDateTime::UNIX_EPOCH,
            },
            &RenderCx {
                instance_name: "Ever One".into(),
                console_url: "https://app.example.test".into(),
            },
        );
        assert_eq!(notice.title, "Job nightly failed");
        let carried: Vec<&str> = notice.fields.iter().map(|f| f.label.as_str()).collect();
        assert!(carried.contains(&"Exit code") && !carried.iter().any(|l| l.contains("reason")));
        assert_eq!(
            events.opener_of("job.recovered").unwrap().event_type,
            "job.failed"
        );
    }
}
