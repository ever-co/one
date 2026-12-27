//! The team events this plugin declares in the catalogue (spec 038 / H17 decision 10, category
//! `team`): `member.*` and `team.transferred`, which `teams` publishes on `team:<id>`. Their data
//! is `{account_id, role}` or `{owner}`: ids and a role name, nothing else.

use ever_one_notify_api::{EventSpec, NotifyEvents, Severity, SpecError};

const TEAM: &str = "team";

/// The team events.
pub(crate) const TEAM_EVENTS: [EventSpec; 4] = [
    EventSpec {
        event_type: "member.joined",
        category: TEAM,
        default_severity: Severity::Info,
        production_severity: None,
        severity_field: None,
        title: "Someone joined the team as {role}",
        summary: "",
        link: Some("/settings/team?tab=members"),
        fields: &[("role", "Role")],
        default_on: true,
        resolved_by: None,
        dedupe_by: &[],
        quiet_when: None,
        read_permission: None,
    },
    EventSpec {
        event_type: "member.role_changed",
        category: TEAM,
        default_severity: Severity::Info,
        production_severity: None,
        severity_field: None,
        title: "A role in the team is now {role}",
        summary: "",
        link: Some("/settings/team?tab=members"),
        fields: &[("role", "Role")],
        default_on: true,
        resolved_by: None,
        dedupe_by: &[],
        quiet_when: None,
        read_permission: None,
    },
    EventSpec {
        event_type: "member.removed",
        category: TEAM,
        default_severity: Severity::Info,
        production_severity: None,
        severity_field: None,
        title: "Someone left the team",
        summary: "",
        link: Some("/settings/team?tab=members"),
        fields: &[],
        default_on: true,
        resolved_by: None,
        dedupe_by: &[],
        quiet_when: None,
        read_permission: None,
    },
    EventSpec {
        event_type: "team.transferred",
        category: TEAM,
        default_severity: Severity::Info,
        production_severity: None,
        severity_field: None,
        title: "The team has a new owner",
        summary: "",
        link: Some("/settings/team"),
        fields: &[],
        default_on: true,
        resolved_by: None,
        dedupe_by: &[],
        quiet_when: None,
        read_permission: None,
    },
];

/// Declares the team events.
///
/// # Errors
/// A declaration whose templates name a field it does not allow.
pub(crate) fn declare(events: &NotifyEvents) -> Result<(), SpecError> {
    for spec in TEAM_EVENTS {
        events.register(spec)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ever_one_notify_api::NotifyEvents;

    use super::{TEAM_EVENTS, declare};

    #[test]
    fn the_team_events_are_declared() {
        let events = NotifyEvents::new();
        declare(&events).unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(events.len(), TEAM_EVENTS.len());
        assert!(events.contains("member.role_changed"));
    }
}
