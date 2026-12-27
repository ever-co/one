//! The notice of a push whose App document has errors (spec 089 / H68 decision 6). Its event
//! carries ids and the first issue's code and place, never a line of the document (decision 58).

use ever_one_notify_api::{EventSpec, NotifyEvents, Severity, SpecError};

/// A push whose document has errors: nothing was released.
pub(crate) const ERRORS: &str = "app_document.errors";

/// What a notice may carry, from the event's data.
const FIELDS: &[(&str, &str)] = &[
    ("commit_short", "Commit"),
    ("path", "File"),
    ("code", "First issue"),
    ("place", "At"),
    ("count", "Errors"),
];

const SPEC: EventSpec = EventSpec {
    event_type: ERRORS,
    category: "app-document",
    default_severity: Severity::Warning,
    production_severity: None,
    severity_field: None,
    title: "The App document of {resource} at {commit_short} has errors; it runs on",
    summary: "",
    link: None,
    fields: FIELDS,
    default_on: true,
    resolved_by: None,
    dedupe_by: &["resource"],
    quiet_when: None,
    read_permission: Some(crate::READ),
};

/// Declares it.
///
/// # Errors
/// A declaration whose template names a field it does not allow.
pub(crate) fn declare(events: &NotifyEvents) -> Result<(), SpecError> {
    events.register(SPEC)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use ever_one_notify_api::NotifyEvents;

    #[test]
    fn the_notice_is_declared() {
        let events = NotifyEvents::new();
        super::declare(&events).unwrap();
        assert!(events.contains(super::ERRORS));
    }
}
