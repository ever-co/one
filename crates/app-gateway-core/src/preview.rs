//! An explicit development input, separate from stored sessions or anything sent by a browser.
use crate::{App, Core, Event, Flow, Head, Millis, Peer, Person, Profile, Reach, Settings, Step};

/// Identities selected by the isolated worker development profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PreviewPerson {
    /// A visitor. No simulated person is present.
    #[default]
    Visitor,
    /// The local sample administrator.
    Ana,
    /// The local sample member.
    Ben,
    /// An additional test person. The local policy alone assigns rights.
    Named(String),
}

impl PreviewPerson {
    pub(crate) fn person(&self) -> Option<Person> {
        let (id, name) = match self {
            Self::Ana => ("per_ana".to_owned(), "Ana"),
            Self::Ben => ("per_ben".to_owned(), "Ben"),
            Self::Named(name)
                if (1..=48).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
            {
                (format!("per_test_{name}"), name.as_str())
            }
            Self::Visitor | Self::Named(_) => return None,
        };
        Some(Person {
            id,
            name: Some(name.into()),
            source: "local".into(),
            email: None,
            email_verified: false,
            picture: None,
            stated_groups: vec![],
        })
    }
}

fn local(settings: &Settings, head: &Head) -> bool {
    matches!(settings.profile, Profile::Local { .. })
        && settings.reach == Reach::Machine
        && settings.gateway == "gtw_local"
        && settings.workspace == "wks_local"
        && settings.pin.owner == "cp_local"
        && settings.home == "apps.localhost"
        && settings.entry.ranges.is_empty()
        && !settings.entry.local_socket
        && matches!(&head.peer, Peer::Address(addr) if addr == "127.0.0.1" || addr == "::1")
        && !head.upgrade()
        && head.method != "OPTIONS"
        && head.all("authorization").next().is_none()
        && head
            .all("sec-fetch-site")
            .all(|site| matches!(site, Some("same-origin" | "none")))
}

/// Private field between the loopback gateway and the worker wrapper.
pub const LOCAL_WORKER_FIELD: &str = "x-ever-local-worker";

const SWITCH_PATH: &str = "/.ever/local";

/// A single, explicitly enabled developer control on the local gateway's home host.
pub struct PreviewControl {
    port: u16,
    pin: crate::Hash,
}

/// Transport work for the local home page, after the core checked the request.
#[derive(PartialEq, Eq, Debug)]
pub enum PreviewAction {
    /// Serve only the empty shell. Loading it cannot change the active person.
    Page,
    /// Ask the trusted development process for its current state or a change.
    Select(Option<String>),
    /// View captured test mail without changing identity.
    Outbox,
    /// View captured local events without changing identity.
    Events,
    /// Reject the request without consulting the test roster.
    Refuse,
}

impl PreviewControl {
    /// Construct a per-run link from the listener port and 32 fresh random bytes
    /// provided by the shell. Keep the link in the developer's terminal only.
    #[must_use]
    pub fn new(port: u16, bytes: &[u8; 32]) -> (Self, String) {
        let key = crate::text::b64(bytes);
        let pin = crate::text::sha256(&key);
        let url = format!("http://apps.localhost:{port}{SWITCH_PATH}#{key}");
        (Self { port, pin }, url)
    }
}

impl Core {
    /// A second terminal can ask a local development gateway to prove ownership.
    /// No browser or forwarded request may use the proof operation. The random
    /// challenge is public. The secret never travels in either direction.
    #[must_use]
    pub fn preview_challenge<'a>(&self, head: &'a Head) -> Option<&'a str> {
        let Profile::Local { port } = self.settings.profile else {
            return None;
        };
        if port == 0
            || head.path != "/.ever/local/proof"
            || head.host != format!("apps.localhost:{port}")
            || head.method != "POST"
            || head.query.is_some()
            || !local(&self.settings, head)
            || [
                "origin",
                "cookie",
                "sec-fetch-site",
                "expect",
                "transfer-encoding",
                "upgrade",
                "forwarded",
                "x-forwarded-for",
                "x-forwarded-host",
                "x-forwarded-proto",
            ]
            .iter()
            .any(|k| head.all(k).next().is_some())
            || head.all("content-length").any(|v| v != Some("0"))
        {
            return None;
        }
        head.one("x-ever-local-challenge")
            .filter(|c| c.len() == 64 && c.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    /// Route only the reserved control path on the exact development origin.
    /// All other requests follow the normal signed policy and request flow.
    #[must_use]
    pub fn preview_action(&self, control: &PreviewControl, head: &Head) -> Option<PreviewAction> {
        let host = format!("apps.localhost:{}", control.port);
        if head.path != SWITCH_PATH || head.host != host {
            return None;
        }
        if control.port == 0
            || self.settings.profile != (Profile::Local { port: control.port })
            || !local(&self.settings, head)
            || head.query.is_some()
            || ["upgrade", "transfer-encoding", "expect"]
                .iter()
                .any(|k| head.all(k).next().is_some())
            || head.all("content-length").any(|v| v != Some("0"))
        {
            return Some(PreviewAction::Refuse);
        }
        if head.method == "GET" {
            return Some(PreviewAction::Page);
        }
        if head.method != "POST"
            || head.one("origin") != Some(self.origin(&self.settings.home).as_str())
            || head.one("sec-fetch-site") != Some("same-origin")
            || !head
                .one("x-ever-preview")
                .is_some_and(|key| key.len() == 43 && crate::text::sha256(key) == control.pin)
        {
            return Some(PreviewAction::Refuse);
        }
        if head.all("x-ever-outbox").next().is_some() {
            return Some(
                match (head.one("x-ever-outbox"), head.all("x-ever-person").next()) {
                    (Some("list"), None) => PreviewAction::Outbox,
                    (Some("events"), None) => PreviewAction::Events,
                    _ => PreviewAction::Refuse,
                },
            );
        }
        if head.all("x-ever-person").next().is_none() {
            return Some(PreviewAction::Select(None));
        }
        let Some(name) = head.one("x-ever-person").filter(|n| {
            (1..=48).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) else {
            return Some(PreviewAction::Refuse);
        };
        Some(PreviewAction::Select(Some(name.into())))
    }
}

impl Core {
    /// Begin a single development request. Capture the selected test person once across all
    /// resumes. Only the ephemeral loopback profile can use the selection.
    pub fn start_preview(
        &mut self,
        head: Head,
        person: PreviewPerson,
        now: Millis,
        random: [u8; 64],
    ) -> (Flow, Step) {
        if !local(&self.settings, &head) {
            return self.start(Event::Request(head), now, random);
        }
        self.begin(Event::Request(head), now, random, person)
    }

    /// The gateway still made its usual access and origin decision. Only the public
    /// development app may receive a synthetic identity, never an administrative request.
    pub(crate) fn preview_identity(
        &self,
        flow: &Flow,
        head: &Head,
        app: &App,
    ) -> Option<(Person, Vec<String>)> {
        let person = flow.preview.person()?;
        if app.id != "app_local"
            || app.environment != "local"
            || !app.everybody
            || !app.host.ends_with(".localhost")
            || !local(&self.settings, head)
        {
            return None;
        }
        let own = self.origin(&app.host);
        if (head.changes() || head.all("origin").next().is_some())
            && head.one("origin") != Some(own.as_str())
        {
            return None;
        }
        let rights = crate::policy::rights_of(flow.policy.as_deref()?, app, &person, flow.now)?;
        Some((person, rights.roles))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entry, Pin};

    fn base() -> (Settings, Head) {
        (
            Settings {
                gateway: "gtw_local".into(),
                workspace: "wks_local".into(),
                home: "apps.localhost".into(),
                pin: Pin {
                    owner: "cp_local".into(),
                    ..Pin::default()
                },
                profile: Profile::Local { port: 41234 },
                entry: Entry::default(),
                reach: Reach::Machine,
            },
            Head {
                host: "app-clock.localhost:41234".into(),
                path: "/".into(),
                peer: Peer::Address("127.0.0.1".into()),
                method: "GET".into(),
                fields: vec![],
                query: None,
            },
        )
    }

    #[test]
    fn only_a_local_terminal_can_ask_for_a_process_proof() {
        let (settings, mut head) = base();
        let core = Core::new(settings.clone());
        head.path = "/.ever/local/proof".into();
        head.host = "apps.localhost:41234".into();
        head.method = "POST".into();
        let challenge = "b9".repeat(32);
        let field = "x-ever-local-challenge";
        head.fields.push((field.into(), challenge.clone().into()));
        assert_eq!(core.preview_challenge(&head), Some(challenge.as_str()));
        for (key, value) in [
            ("origin", "null"),
            ("cookie", "value"),
            ("sec-fetch-site", "none"),
            ("x-forwarded-host", "apps.localhost"),
            ("transfer-encoding", "chunked"),
            ("content-length", "1"),
            (field, &challenge),
        ] {
            let mut changed = head.clone();
            changed.fields.push((key.into(), value.into()));
            assert!(core.preview_challenge(&changed).is_none());
        }
        for changed in [
            Head {
                host: "app-clock.localhost:41234".into(),
                ..head.clone()
            },
            Head {
                method: "GET".into(),
                ..head.clone()
            },
            Head {
                peer: Peer::Address("192.0.2.1".into()),
                ..head.clone()
            },
            Head {
                query: Some("why".into()),
                ..head.clone()
            },
            Head {
                fields: vec![(field.into(), "short".into())],
                ..head.clone()
            },
        ] {
            assert!(core.preview_challenge(&changed).is_none());
        }
        let hosted = Core::new(Settings {
            profile: Profile::Web,
            ..settings
        });
        assert!(hosted.preview_challenge(&head).is_none());
    }

    #[test]
    fn only_a_proved_request_on_the_development_home_can_request_a_change() {
        let (settings, mut head) = base();
        let core = Core::new(settings.clone());
        let (control, link) = PreviewControl::new(41234, &[4; 32]);
        let key = link.split_once('#').map(|(_, key)| key).unwrap_or_default();
        assert_eq!(core.preview_action(&control, &head), None);
        head.path = SWITCH_PATH.into();
        assert_eq!(core.preview_action(&control, &head), None);
        head.host = "apps.localhost:41234".into();
        assert_eq!(
            core.preview_action(&control, &head),
            Some(PreviewAction::Page)
        );
        head.method = "POST".into();
        assert_eq!(
            core.preview_action(&control, &head),
            Some(PreviewAction::Refuse)
        );
        for (k, v) in [
            ("origin", "http://apps.localhost:41234"),
            ("sec-fetch-site", "same-origin"),
            ("x-ever-preview", key),
        ] {
            head.fields.push((k.into(), v.into()));
        }
        assert_eq!(
            core.preview_action(&control, &head),
            Some(PreviewAction::Select(None))
        );
        let mut events = head.clone();
        events
            .fields
            .push(("x-ever-outbox".into(), "events".into()));
        assert_eq!(
            core.preview_action(&control, &events),
            Some(PreviewAction::Events)
        );
        let mut combined = events.clone();
        combined
            .fields
            .push(("x-ever-outbox".into(), "list".into()));
        assert_eq!(
            core.preview_action(&control, &combined),
            Some(PreviewAction::Refuse)
        );
        events.fields.push(("x-ever-person".into(), "Ana".into()));
        assert_eq!(
            core.preview_action(&control, &events),
            Some(PreviewAction::Refuse)
        );
        let mut mail = head.clone();
        mail.fields.push(("x-ever-outbox".into(), "list".into()));
        assert_eq!(
            core.preview_action(&control, &mail),
            Some(PreviewAction::Outbox)
        );
        mail.fields.push(("x-ever-outbox".into(), "list".into()));
        assert_eq!(
            core.preview_action(&control, &mail),
            Some(PreviewAction::Refuse)
        );
        head.fields.push(("x-ever-person".into(), "Ana".into()));
        assert_eq!(
            core.preview_action(&control, &head),
            Some(PreviewAction::Select(Some("Ana".into())))
        );
        for extra in [
            "origin",
            "x-ever-person",
            "x-ever-outbox",
            "x-ever-preview",
            "sec-fetch-site",
            "transfer-encoding",
            "authorization",
            "upgrade",
            "content-length",
        ] {
            let mut changed = head.clone();
            changed.fields.push((extra.into(), "other".into()));
            assert_eq!(
                core.preview_action(&control, &changed),
                Some(PreviewAction::Refuse)
            );
        }
        let (other, _) = PreviewControl::new(41234, &[5; 32]);
        assert_eq!(
            core.preview_action(&other, &head),
            Some(PreviewAction::Refuse)
        );
        let hosted = Core::new(Settings {
            profile: Profile::Web,
            ..settings
        });
        assert_eq!(
            hosted.preview_action(&control, &head),
            Some(PreviewAction::Refuse)
        );
    }

    #[test]
    fn only_a_direct_development_request_can_select_a_person() {
        let (settings, head) = base();
        assert!(local(&settings, &head));
        for reach in [Reach::Node, Reach::Cluster, Reach::Edge] {
            assert!(!local(
                &Settings {
                    reach,
                    ..settings.clone()
                },
                &head
            ));
        }
        for changed in [
            Settings {
                profile: Profile::Web,
                ..settings.clone()
            },
            Settings {
                workspace: "wks_remote".into(),
                ..settings.clone()
            },
            Settings {
                gateway: "gtw_other".into(),
                ..settings.clone()
            },
            Settings {
                home: "other.localhost".into(),
                ..settings.clone()
            },
            Settings {
                pin: Pin::default(),
                ..settings.clone()
            },
            Settings {
                entry: Entry {
                    local_socket: true,
                    ..Entry::default()
                },
                ..settings.clone()
            },
        ] {
            assert!(!local(&changed, &head));
        }
        for peer in [Peer::LocalSocket, Peer::Address("192.0.2.1".into())] {
            assert!(!local(
                &settings,
                &Head {
                    peer,
                    ..head.clone()
                }
            ));
        }
        for (field, value) in [
            ("authorization", "present"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-site", "cross-site"),
        ] {
            assert!(!local(
                &settings,
                &Head {
                    fields: vec![(field.into(), value.into())],
                    ..head.clone()
                }
            ));
        }
        assert!(!local(
            &settings,
            &Head {
                method: "OPTIONS".into(),
                ..head
            }
        ));
    }

    #[test]
    fn ordinary_start_has_no_test_person_and_selection_stays_with_one_request() {
        let (settings, head) = base();
        let mut core = Core::new(settings);
        let (first, _) = core.start_preview(head.clone(), PreviewPerson::Ana, 10, [1; 64]);
        let (next, _) = core.start_preview(head.clone(), PreviewPerson::Ben, 20, [2; 64]);
        let (ordinary, _) = core.start(Event::Request(head), 30, [3; 64]);
        assert_eq!(ordinary.preview, PreviewPerson::Visitor);
        assert!(ordinary.preview.person().is_none());
        assert_eq!(first.preview, PreviewPerson::Ana);
        assert_eq!(next.preview, PreviewPerson::Ben);
    }
}
