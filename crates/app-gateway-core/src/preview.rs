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
