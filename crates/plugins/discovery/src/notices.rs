//! The `discovery.*` events in the notification catalogue (spec 080 decision 18; spec 038
//! / H17 decision 10): what a scan found, changed, lost or found again, what it newly noted on an
//! item, what it found too much of to tell one by one, and what was adopted or released. They are declared into the
//! `NotifyEvents` slot when the server has one: this plugin talks to the `notify` contract only
//! and depends on no notifications plugin.
//!
//! - **Who is told.** Whoever a team's rule sends them to: a rule naming these events or the
//!   `discovery` category. Of the default rules, only "Critical anywhere" takes any: a critical
//!   `noted` (a certificate that has ended) is a critical notice, so it reaches the inbox of the
//!   members it sends to, as intended. The default rule for production does
//!   not, since no discovery notice is about an environment (`default_on: false` is what the
//!   console shows, and nothing reads it yet). Only members who hold `discovery:read` receive them
//!   in their inbox or by email (`read_permission`), since a notice names the team's containers
//!   and services; a chat or webhook destination receives whatever its rule sends.
//! - **What tells nobody** (`quiet_when: "quiet"`; scenario 4, A-H59-6):
//!   - a place's first scan, which records everything as found (`first_scan`);
//!   - a probe's first look at a place scanned before (`first_look`): a probe that failed or was
//!     skipped on the first scan, or came with an agent upgrade, reports what was already there;
//!   - a crowded scan's `found`, `changed` and warning `noted` events without a stage (more than
//!     `scan::CROWD`, counted together, that would tell): the scan's `discovery.scan.finished`
//!     tells how many there were instead, and links to the place. It covers the item events it
//!     counts (`covers`, spec 038), so a rule or a preference that names `discovery.item.found`
//!     or `.noted` hears of the crowd through it (a rollout or a drained node).
//!     `gone`, `back`, a critical `noted` and one with a stage (a certificate's appearance) tell
//!     one by one up to the cap, so a rule that names them alone hears of each, and a `back`
//!     resolves its `gone`;
//!   - a `noted` that only steps a note's stage down (`restaged`: a certificate went from 21 days
//!     to 14): people are told when the note appears, a workflow follows the steps.
//! - **Noted** (`discovery.item.noted`, `crate::noted`): a warning or critical note an item did
//!   not carry at its last scan, or carries at a higher level, as severe as the note, named in
//!   this plugin's own words (`said`, from the note's code and days only; the title is the item's
//!   name and `said`, the summary `said` alone, so a cut title leaves it whole). One per item,
//!   code and level, so the router's noise control holds a repeat but not a rise. Never on a
//!   place's first scan or a probe's first look, never `port.public` until the host firewall's
//!   reader proves a verdict of `public`. At most `noted::NOTED_CAP` a scan; the rest are
//!   told by the next one, never dropped.
//! - **Once.** An item event is one change of one item, and the router writes one notice per
//!   event. A probe that was skipped or failed never makes its items gone (decision 17), so it
//!   never sends a gone notice either. A change past the outbox cap (`scan::EVENT_CAP`, which only
//!   `gone` and `back` can fill with what tells: every `noted` fits, the outbox takes them first)
//!   is told by the scan's notice, never dropped silently, though a `back` told there resolves no
//!   `gone`. One adopt call tells once per place, naming how many it adopted there.
//! - **What a notice carries**: the item's name, kind, class and state and the place's kind and
//!   id; for a scan, how many changes it tells and the worst; for an adoption, its name (and for
//!   an adopt call, how many), item key and place. Never an item's facts. `gone` opens a condition
//!   that `back` resolves, per item. An adoption's actor is who adopted or released it, so once
//!   H17 routes personal rules, a person's own rule can keep their own act out of their inbox
//!   (`actor_is_me`).
//!
//! Not declared yet: digests, which wait on H17's `notifications.digest` (spec 038). Until
//! then, an item that keeps changing (a container in a crash loop) tells each change.

use ever_one_notify_api::{EventSpec, NotifyEvents, Severity, SpecError};

/// The catalogue's category.
const CATEGORY: &str = "discovery";
/// What a member needs to receive any of them.
const READ: Option<&str> = Some("discovery:read");
/// The flag every one of them carries: a first scan, a probe's first look, a crowded scan or the
/// rest of an adopt call, which tells nobody.
const QUIET: Option<&str> = Some("quiet");
/// A place's page in the console.
const PLACE: Option<&str> = Some("/discovery/{source_kind}/{source_id}");
/// A place's Adopted tab.
const ADOPTED_TAB: Option<&str> = Some("/discovery/{source_kind}/{source_id}?tab=adopted");

/// What an item's notice may carry: names and ids from the item event, never its facts.
const ITEM_FIELDS: &[(&str, &str)] = &[
    ("name", "Name"),
    ("kind", "Kind"),
    ("class", "Class"),
    ("state", "State"),
    ("source_kind", "Place kind"),
    ("source_id", "Place"),
    ("id", "Item"),
];

/// What a release's notice may carry.
const ADOPTION_FIELDS: &[(&str, &str)] = &[
    ("name", "Name"),
    ("key", "Item"),
    ("source_kind", "Place kind"),
    ("source_id", "Place"),
    ("id", "Adoption"),
];

/// What an adopt call's notice may carry: what it adopted at the place and how many.
const ADOPTED_FIELDS: &[(&str, &str)] = &[
    ("what", "Adopted"),
    ("count", "Items"),
    ("source_kind", "Place kind"),
    ("source_id", "Place"),
    ("id", "Adoption"),
];

/// What a `noted` notice may carry: the item's name and kind, what is noted in this plugin's words,
/// the note's code and level, and the place. Never a value of the note but through `said`.
const NOTED_FIELDS: &[(&str, &str)] = &[
    ("name", "Name"),
    ("said", "Note"),
    ("code", "Code"),
    ("level", "Level"),
    ("kind", "Kind"),
    ("source_kind", "Place kind"),
    ("source_id", "Place"),
    ("id", "Item"),
];

/// What a scan's notice may carry: how many changes it tells and the worst of them. Not the
/// scan's totals, which also count what was told one by one and
/// what a first look found.
const SCAN_FIELDS: &[(&str, &str)] = &[
    ("untold", "Changes"),
    ("severity", "Worst"),
    ("source_kind", "Place kind"),
    ("source_id", "Place"),
    ("id", "Scan"),
];

/// An item event's declaration.
const fn item(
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
        link: PLACE,
        fields: ITEM_FIELDS,
        default_on: false,
        resolved_by,
        dedupe_by: &["id"],
        quiet_when: QUIET,
        read_permission: READ,
    }
}

/// An adoption event's declaration.
const fn adoption(
    event_type: &'static str,
    title: &'static str,
    fields: &'static [(&'static str, &'static str)],
) -> EventSpec {
    EventSpec {
        event_type,
        category: CATEGORY,
        default_severity: Severity::Info,
        production_severity: None,
        severity_field: None,
        title,
        summary: "",
        link: ADOPTED_TAB,
        fields,
        default_on: false,
        resolved_by: None,
        dedupe_by: &["id"],
        quiet_when: QUIET,
        read_permission: READ,
    }
}

/// The scan's declaration: it tells the changes its item events did
/// not, as severe as the worst of them, and is quiet when there are none.
const SCAN: EventSpec = EventSpec {
    event_type: "discovery.scan.finished",
    category: CATEGORY,
    default_severity: Severity::Info,
    production_severity: None,
    severity_field: Some("severity"),
    title: "A scan found {untold} changes",
    summary: "Too many to tell one by one: open the place to see them.",
    link: PLACE,
    fields: SCAN_FIELDS,
    default_on: false,
    resolved_by: None,
    dedupe_by: &["id"],
    quiet_when: QUIET,
    read_permission: READ,
};

/// `discovery.item.noted` (the notes half): as severe as the note, one per item, code and level
/// (the router's noise control holds a notice whose key it sent
/// within a day, so a rise from warning to critical needs a key of its own to be told). The
/// summary is `said` whole: a title is cut at the notice's limit, and a long
/// item name would leave it reading "<name>: The certif…".
const NOTED: EventSpec = EventSpec {
    event_type: "discovery.item.noted",
    category: CATEGORY,
    default_severity: Severity::Warning,
    production_severity: None,
    severity_field: Some("level"),
    title: "{name}: {said}",
    summary: "{said}",
    link: PLACE,
    fields: NOTED_FIELDS,
    default_on: false,
    resolved_by: None,
    dedupe_by: &["id", "code", "level"],
    quiet_when: QUIET,
    read_permission: READ,
};

/// The declarations, by event type.
pub(crate) const EVENTS: [EventSpec; 8] = [
    item(
        "discovery.item.found",
        Severity::Info,
        "Found a new {kind}: {name}",
        None,
    ),
    item(
        "discovery.item.changed",
        Severity::Info,
        "{name} changed",
        None,
    ),
    item(
        "discovery.item.gone",
        Severity::Warning,
        "{name} is gone",
        Some("discovery.item.back"),
    ),
    item(
        "discovery.item.back",
        Severity::Success,
        "{name} is back",
        None,
    ),
    NOTED,
    adoption(
        "discovery.adopted",
        "Adopted in place: {what}",
        ADOPTED_FIELDS,
    ),
    adoption("discovery.released", "{name} was released", ADOPTION_FIELDS),
    SCAN,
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

    use ever_one_notify_api::{EventFacts, Notice, NoticeState, NotifyEvents, RenderCx, Severity};
    use serde_json::{Value, json};
    use time::OffsetDateTime;

    use super::{EVENTS, declare};
    use crate::store;

    fn cx() -> RenderCx {
        RenderCx {
            instance_name: "Ever One".into(),
            console_url: "https://app.example.test".into(),
        }
    }

    fn notice(events: &NotifyEvents, event_type: &str, data: &Value) -> Notice {
        let spec = events.get(event_type).unwrap();
        let opener = events.opener_of(event_type);
        Notice::from_event(
            &spec,
            opener.as_ref(),
            EventFacts {
                event_id: "evt_1",
                event_type,
                data,
                workspace: "ws_1",
                occurred_at: OffsetDateTime::UNIX_EPOCH,
            },
            &cx(),
        )
    }

    /// Every event the plugin publishes for people to hear about is declared, in its own
    /// category, readable only with `discovery:read`, and allows only fields its outbox event
    /// carries (the templates are checked against the allow-list when they register).
    #[test]
    fn the_declarations_register_and_allow_only_what_the_events_carry() {
        let events = NotifyEvents::new();
        declare(&events).unwrap();
        let declared: Vec<&str> = EVENTS.iter().map(|s| s.event_type).collect();
        assert_eq!(
            declared,
            [
                "discovery.item.found",
                "discovery.item.changed",
                "discovery.item.gone",
                "discovery.item.back",
                "discovery.item.noted",
                "discovery.adopted",
                "discovery.released",
                "discovery.scan.finished",
            ]
        );
        for spec in EVENTS {
            assert!(events.contains(spec.event_type));
            assert_eq!(spec.category, "discovery");
            assert_eq!(spec.read_permission, Some("discovery:read"));
            let carried = if spec.event_type == "discovery.item.noted" {
                store::NOTED_EVENT_FIELDS
            } else if spec.event_type.starts_with("discovery.item.") {
                store::ITEM_EVENT_FIELDS
            } else if spec.event_type == "discovery.scan.finished" {
                store::SCAN_FIELDS
            } else {
                store::ADOPTION_FIELDS
            };
            for (field, _) in spec.fields {
                assert!(
                    carried.contains(field),
                    "{}: `{field}` is not in what the event carries",
                    spec.event_type
                );
            }
        }
    }

    /// Scenario 4: every event is quiet exactly when the plugin says so (`quiet`, which a first
    /// scan, a probe's first look, a crowd of found and changed items and the rest of an adopt call
    /// set); `first_scan` alone no longer decides, and a missing flag tells.
    #[test]
    fn every_event_is_quiet_when_its_quiet_flag_says_so() {
        for spec in &EVENTS {
            assert_eq!(spec.quiet_when, Some("quiet"), "{}", spec.event_type);
            assert!(spec.quiet(&json!({ "quiet": true })), "{}", spec.event_type);
            for data in [
                json!({ "quiet": false }),
                json!({}),
                json!({ "first_scan": true, "quiet": false }),
            ] {
                assert!(!spec.quiet(&data), "{}: {data}", spec.event_type);
            }
        }
    }

    /// A notice reads in names and links to the place; what the item holds never reaches it, and
    /// `back` resolves the `gone` of the same item.
    #[test]
    fn a_notice_names_the_item_and_links_to_its_place() {
        let events = NotifyEvents::new();
        declare(&events).unwrap();
        let data = json!({
            "id": "itm_1", "key": "container:shop-cache-1", "kind": "container",
            "name": "shop-cache-1", "state": "exited", "class": "cache",
            "source_kind": "node", "source_id": "srv_1", "scan": "scn_1",
            "changed": ["image"], "first_scan": false, "workspace_id": "ws_1",
            "attrs": { "env": { "DB_PASSWORD": "planted-sentinel" } },
        });
        let gone = notice(&events, "discovery.item.gone", &data);
        assert_eq!(gone.title, "shop-cache-1 is gone");
        assert_eq!(gone.severity, Severity::Warning);
        assert_eq!(gone.category, "discovery");
        assert_eq!(
            gone.links[0].url,
            "https://app.example.test/discovery/node/srv_1"
        );
        assert!(
            !serde_json::to_string(&gone)
                .unwrap()
                .contains("planted-sentinel")
        );
        let back = notice(&events, "discovery.item.back", &data);
        assert_eq!(back.title, "shop-cache-1 is back");
        assert_eq!(
            (gone.state, back.state),
            (NoticeState::Open, NoticeState::Resolved)
        );
        assert_eq!(gone.dedupe_key, back.dedupe_key);
        assert_eq!(
            notice(&events, "discovery.item.found", &data).title,
            "Found a new container: shop-cache-1"
        );
        let adopted = notice(
            &events,
            "discovery.adopted",
            &json!({ "id": "adp_1", "name": "shop", "key": "stack:shop", "what": "shop and 2 more",
                     "count": 3, "source_kind": "node", "source_id": "srv_1",
                     "actor_id": "acc_1" }),
        );
        assert_eq!(adopted.title, "Adopted in place: shop and 2 more");
        assert_eq!(adopted.actor.as_deref(), Some("acc_1"), "who adopted");
        assert_eq!(
            adopted.links[0].url,
            "https://app.example.test/discovery/node/srv_1?tab=adopted"
        );
        let released = notice(
            &events,
            "discovery.released",
            &json!({ "id": "adp_1", "name": "shop", "key": "stack:shop",
                     "source_kind": "node", "source_id": "srv 1/2", "actor_id": "acc_2" }),
        );
        assert_eq!(released.title, "shop was released");
        assert_eq!(released.actor.as_deref(), Some("acc_2"), "who released");
        assert_eq!(
            released.links[0].url,
            "https://app.example.test/discovery/node/srv%201%2F2?tab=adopted",
            "a place id stays one segment of the link"
        );
    }

    /// A scan's notice names how many changes it tells and links to
    /// the place; it is as severe as the worst of them, so a rule that takes only warnings still
    /// hears of a scan past the cap in which something went. It carries that count
    /// and that severity, not the scan's totals.
    #[test]
    fn a_scans_notice_tells_the_count_as_severe_as_the_worst() {
        let events = NotifyEvents::new();
        declare(&events).unwrap();
        let data = |severity: &str| {
            json!({ "id": "scn_1", "source_kind": "node", "source_id": "srv_1", "status": "ok",
                    "first_scan": false, "items": 300, "found": 0, "changed": 258, "gone": 2,
                    "back": 0, "events_omitted": 60, "untold": 260, "severity": severity,
                    "quiet": false, "workspace_id": "ws_1" })
        };
        let warned = notice(&events, "discovery.scan.finished", &data("warning"));
        assert_eq!(warned.title, "A scan found 260 changes");
        assert_eq!(warned.severity, Severity::Warning);
        let fields: Vec<(&str, &str)> = warned
            .fields
            .iter()
            .map(|f| (f.label.as_str(), f.value.as_str()))
            .collect();
        assert_eq!(
            fields,
            vec![
                ("Changes", "260"),
                ("Worst", "warning"),
                ("Place kind", "node"),
                ("Place", "srv_1"),
                ("Scan", "scn_1"),
            ]
        );
        assert_eq!(
            warned.links[0].url,
            "https://app.example.test/discovery/node/srv_1"
        );
        assert_eq!(
            notice(&events, "discovery.scan.finished", &data("info")).severity,
            Severity::Info
        );
    }

    /// The notes half: a `noted` notice names the item and what is noted in this plugin's words,
    /// with `said` whole in its summary, is as severe as the note, and dedupes per item, code and
    /// level; a step of a stage is quiet; the note's other values never reach it.
    #[test]
    fn a_noted_notice_says_what_is_noted_as_severe_as_the_note() {
        let events = NotifyEvents::new();
        declare(&events).unwrap();
        let data = |level: &str, code: &str, restaged: bool| {
            json!({
                "id": "itm_1", "key": "certificate:ab12", "kind": "certificate", "name": "shop.example",
                "state": "running", "class": null, "source_kind": "node", "source_id": "srv_1",
                "scan": "scn_2", "changed": [code], "first_scan": false, "first_look": false,
                "quiet": restaged, "workspace_id": "ws_1", "code": code, "level": level,
                "days": 12, "stage": 14, "from_stage": if restaged { json!(21) } else { json!(null) },
                "restaged": restaged, "said": "the certificate ends in 12 days",
                "attrs": { "serial": "planted-sentinel" },
            })
        };
        let warned = notice(
            &events,
            "discovery.item.noted",
            &data("warning", "certificate.expiring", false),
        );
        assert_eq!(
            warned.title,
            "shop.example: the certificate ends in 12 days"
        );
        assert_eq!(warned.summary, "the certificate ends in 12 days");
        // A long name cuts the title, never the summary.
        let mut long = data("warning", "certificate.expiring", false);
        long["name"] = json!("a".repeat(150));
        let cut = notice(&events, "discovery.item.noted", &long);
        assert!(!cut.title.contains("12 days"), "control: the title is cut");
        assert_eq!(cut.summary, "the certificate ends in 12 days");
        assert_eq!(warned.severity, Severity::Warning);
        assert_eq!(
            warned.links[0].url,
            "https://app.example.test/discovery/node/srv_1"
        );
        assert!(
            !serde_json::to_string(&warned)
                .unwrap()
                .contains("planted-sentinel")
        );
        let critical = notice(
            &events,
            "discovery.item.noted",
            &data("critical", "certificate.expired", false),
        );
        assert_eq!(critical.severity, Severity::Critical);
        assert_ne!(
            warned.dedupe_key, critical.dedupe_key,
            "one per item and code"
        );
        // A rise of the same item and code is a key of its own,
        // so the router's noise control does not hold it as a repeat of the warning; the same
        // note at the same level keeps its key, and is held.
        let risen = notice(
            &events,
            "discovery.item.noted",
            &data("critical", "certificate.expiring", false),
        );
        assert_ne!(
            warned.dedupe_key, risen.dedupe_key,
            "a rise is not a repeat"
        );
        let again = notice(
            &events,
            "discovery.item.noted",
            &data("warning", "certificate.expiring", false),
        );
        assert_eq!(warned.dedupe_key, again.dedupe_key, "control: a repeat");
        let spec = events.get("discovery.item.noted").unwrap();
        assert!(spec.quiet(&data("warning", "certificate.expiring", true)));
        assert!(!spec.quiet(&data("warning", "certificate.expiring", false)));
    }
}
