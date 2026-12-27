//! The policy document (S2 section 5): everything a gateway needs to decide, signed by the workspace's
//! policy key. It never holds a secret.
//!
//! A field nobody knows is refused, here and at the gateway (`policy_refused`, reason `field_unknown`): it
//! may be one that closes something. One therefore writes the newest form that the gateway has reported
//! ([`PROTOCOL`]). The gateway reads the document with the shared crate `ever-app-policy`; a test here holds
//! the two descriptions together.

use ever_app_spec::Right;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;

/// The form of the document these types read and write.
pub const PROTOCOL: u32 = 1;

/// One version of the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    /// The form of the document ([`PROTOCOL`]). One writes the newest form a gateway has reported.
    pub protocol: u32,
    /// The gateway it is for (`gtw_…`). Every other one refuses it.
    pub gateway: String,
    /// Only ever goes up.
    pub version: u64,
    /// The last change made at the gateway itself that this version has taken in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_seen: Option<LocalChange>,
    /// When One wrote it.
    #[serde(with = "seconds")]
    pub issued_at: OffsetDateTime,
    /// How long until the console warns, as an ISO 8601 duration (`PT24H`).
    pub stale_after: String,
    /// How long until nothing that needs One is offered any more, likewise (`P30D`).
    pub refuse_after: String,
    /// The workspace (`wks_…`).
    pub workspace: String,
    /// The installation that writes this gateway's documents (`cp_…`).
    pub owner: String,
    /// The apps behind the gateway.
    pub apps: Vec<AppEntry>,
    /// The people with a right at this gateway, and no others.
    pub people: Vec<Person>,
    /// Their groups.
    pub groups: Vec<Group>,
    /// The limits of the services ([`crate::ServicesPart`]).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub limits: Map<String, Value>,
    /// The workspace's settings for signing in.
    #[serde(default, skip_serializing_if = "SignInRules::is_default")]
    pub sign_in: SignInRules,
}

/// The workspace's settings for signing in. What is left out has the default of S2 section 5.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignInRules {
    /// How long sign-ins last.
    #[serde(default, skip_serializing_if = "Lifetimes::is_default")]
    pub lifetimes: Lifetimes,
    /// Who needs a second factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_factor: Option<SecondFactor>,
    /// Apps close when the document is older than `refuseAfter`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fail_closed: bool,
}

impl SignInRules {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// How long sign-ins last, each as `P<n>D`, `PT<n>H` or `PT<n>M`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lifetimes {
    /// At the gateway's home, without use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// At an app, without use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// For administration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin: Option<String>,
    /// How long a sign-in counts as fresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh: Option<String>,
}

impl Lifetimes {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Who needs a second factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecondFactor {
    /// Nobody.
    Off,
    /// The administrators. This is the default.
    Admins,
    /// Everyone.
    Everyone,
}

/// A change an administrator made at the gateway itself (S2 section 5, rule 5). The number alone is not
/// enough: a store that began anew counts from one again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalChange {
    /// Its number in the gateway's store.
    pub number: u64,
    /// Its random id (`lch_…`).
    pub id: String,
}

/// One app in one environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppEntry {
    /// The app (`app_…`).
    pub id: String,
    /// The environment; a preview's is `preview:<name>`. An identity token names both.
    pub environment: String,
    /// The app's exact host.
    pub host: String,
    /// Where the gateway sends what passes.
    pub route: AppUpstream,
    /// Who may open it and what it opens.
    pub access: Access,
    /// How the app learns who is there.
    #[serde(default)]
    pub sign_in: AppSignIn,
    /// The rights at this app. Several add up.
    #[serde(default)]
    pub grants: Vec<Grant>,
    /// Paths only the gateway calls (events, incoming mail, schedules): 404 from outside.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_paths: Vec<String>,
    /// Paths of the app's document that a test call may ask: health, and the check after a release.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_paths: Vec<String>,
    /// What One last said about the app; left out, the gateway knows only what it sees itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::AppState>,
    /// Whether it takes changes; left out, it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<AppMode>,
    /// When a read-only app takes changes again.
    #[serde(
        default,
        with = "seconds::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<OffsetDateTime>,
    /// What the app may use of the platform's services ([`crate::ServicesPart`]).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub services: Map<String, Value>,
}

/// Where an app is, seen from its gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppUpstream {
    /// At the edge, for an app that runs elsewhere: a host that only the gateway reaches.
    Inner(String),
    /// In a cluster: the app's service, `http://<name>.<namespace>:<port>`.
    Service(String),
    /// At the edge: the binding to the app's worker.
    Binding(String),
    /// On a node or on a person's computer: the app's port.
    Port(u16),
}

/// What the app's document proposed and a person accepted (the App spec's block `access`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Access {
    /// Who may open it without a grant.
    #[serde(default)]
    pub default: DefaultAccess,
    /// What anybody may call.
    #[serde(default)]
    pub public_routes: Vec<PublicRoute>,
    /// The app's own roles, besides `user` and `admin`.
    #[serde(default)]
    pub roles: Vec<String>,
    /// `https` origins of other sites whose pages may call the app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_origins: Vec<String>,
    /// `https` origins that may show the app in a frame.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frameable: Vec<String>,
    /// Who may load the app's files into a page.
    #[serde(default)]
    pub resource_policy: ResourcePolicy,
    /// Who answers a browser's question before a request from another origin.
    #[serde(default)]
    pub cors: AnsweredBy,
    /// Whether a workspace admin opens it without a recorded emergency step.
    #[serde(default = "yes")]
    pub admins_may_open: bool,
}

const fn yes() -> bool {
    true
}

impl Default for Access {
    fn default() -> Self {
        Self {
            default: DefaultAccess::default(),
            public_routes: Vec::new(),
            roles: Vec::new(),
            foreign_origins: Vec::new(),
            frameable: Vec::new(),
            resource_policy: ResourcePolicy::default(),
            cors: AnsweredBy::default(),
            admins_may_open: true,
        }
    }
}

/// Who may open an app without a grant, from the fewest people to everybody.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum DefaultAccess {
    /// Nobody: a grant is needed.
    Invited,
    /// Every member of the workspace.
    #[default]
    Members,
    /// Whoever signed in at the gateway.
    SignedIn,
    /// Anybody.
    Public,
}

/// A path anybody may call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicRoute {
    /// An exact path, or a prefix that ends in `/*`.
    pub path: String,
    /// The methods. Without a list they are `GET` and `HEAD`; an empty list lets nothing through, and is
    /// written as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub methods: Option<Vec<String>>,
    /// For other systems (a webhook): no session is looked at, the app checks the caller.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub token_only: bool,
}

/// The default of `Cross-Origin-Resource-Policy` on the app's answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResourcePolicy {
    /// Only the app's own pages.
    #[default]
    SameOrigin,
    /// Any page.
    CrossOrigin,
}

/// Who answers a browser's question before a request from another origin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnsweredBy {
    /// The gateway, from the grants and the listed origins.
    #[default]
    Gateway,
    /// The app itself.
    App,
}

/// How an app learns who is there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSignIn {
    /// The way.
    #[serde(default)]
    pub mode: SignInMode,
    /// The header names of [`SignInMode::Headers`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<SignInHeaders>,
}

/// The ways an app learns who is there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignInMode {
    /// The signed identity token of S2 section 4.
    #[default]
    Identity,
    /// Plain headers, only where nothing but the gateway reaches the app.
    Headers,
    /// The app is a client of the gateway's own authorisation server.
    Oidc,
    /// The app has accounts of its own.
    Own,
}

/// The names of the plain headers an app reads; each is dropped from outside requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInHeaders {
    /// The person's stable id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// The name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The roles, separated by commas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<String>,
}

/// One right at one app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Grant {
    /// Whom it is for ([`Subject`]).
    pub subject: String,
    /// The role it gives.
    pub role: String,
    /// With a source: only its addresses of this mail domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_domain: Option<String>,
    /// When it ends.
    #[serde(
        default,
        with = "seconds::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<OffsetDateTime>,
}

/// Whom a grant is for (S2 section 5, rule 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject<'a> {
    /// `per_…`
    Person(&'a str),
    /// `grp_…`
    Group(&'a str),
    /// `admins`: the workspace's admins.
    Admins,
    /// `members`: every member of the workspace.
    Members,
    /// `source:<id>`: everyone who signs in through this source.
    Source(&'a str),
    /// `app:<id>`: another app behind the same gateway.
    App(&'a str),
    /// `agt_…`
    Agent(&'a str),
    /// `svc_…`
    Service(&'a str),
}

impl<'a> Subject<'a> {
    /// Reads a subject. `None` is a kind this version does not know: it gives no right.
    #[must_use]
    pub fn parse(text: &'a str) -> Option<Self> {
        let named = |id: &'a str| (!id.is_empty()).then_some(id);
        match text {
            "admins" => return Some(Self::Admins),
            "members" => return Some(Self::Members),
            _ => {}
        }
        if let Some(id) = text.strip_prefix("source:") {
            return named(id).map(Self::Source);
        }
        if let Some(id) = text.strip_prefix("app:") {
            return named(id).map(Self::App);
        }
        let (kind, id) = text.split_once('_')?;
        named(id)?;
        match kind {
            "per" => Some(Self::Person(text)),
            "grp" => Some(Self::Group(text)),
            "agt" => Some(Self::Agent(text)),
            "svc" => Some(Self::Service(text)),
            _ => None,
        }
    }
}

/// What an app does besides its usual work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppMode {
    /// Only reads pass, and no connection stays open: the app is being moved.
    ReadOnly,
}

/// A person with a right at this gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Person {
    /// The person (`per_…`).
    pub id: String,
    /// Whether they may come in.
    pub status: PersonStatus,
    /// Their groups (`grp_…`).
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Whether a person may come in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersonStatus {
    /// Yes.
    Active,
    /// Not now; the rights stay for the way back.
    Paused,
    /// No more.
    Removed,
}

/// A group of people.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    /// The group (`grp_…`).
    pub id: String,
    /// Its name, for people.
    pub name: String,
    /// What a sign-in source calls it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<String>,
}

/// Who can open an app, what is public and what else it may do, as a deploy plan shows it to a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessSummary {
    /// Each right of the app in an English sentence; who may open it without a grant comes first.
    pub rights: Vec<String>,
    /// Whom the grants name, each once, in their order.
    pub granted: Vec<String>,
}

impl AccessSummary {
    /// The summary of an app's rights ([`ever_app_spec::rights_of`]) and grants.
    #[must_use]
    pub fn of(rights: &[Right], grants: &[Grant]) -> Self {
        let mut granted: Vec<String> = Vec::new();
        for grant in grants {
            if !granted.contains(&grant.subject) {
                granted.push(grant.subject.clone());
            }
        }
        Self {
            rights: rights.iter().map(ToString::to_string).collect(),
            granted,
        }
    }
}

/// Times in whole seconds of UTC. RFC 3339 allows up to nine digits after them and every offset; the
/// document does not, because two programs have to read the same bytes the same way.
mod seconds {
    use serde::{Deserializer, Serializer};
    use time::{OffsetDateTime, UtcOffset, serde::rfc3339};

    fn whole(at: OffsetDateTime) -> OffsetDateTime {
        let at = at.to_offset(UtcOffset::UTC);
        at.replace_nanosecond(0).unwrap_or(at)
    }

    pub(super) fn serialize<S: Serializer>(at: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
        rfc3339::serialize(&whole(*at), s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<OffsetDateTime, D::Error> {
        rfc3339::deserialize(d)
    }

    pub(super) mod option {
        use super::{Deserializer, OffsetDateTime, Serializer, rfc3339, whole};

        #[expect(
            clippy::ref_option,
            reason = "serde calls it with a reference to the field"
        )]
        pub(in super::super) fn serialize<S: Serializer>(
            at: &Option<OffsetDateTime>,
            s: S,
        ) -> Result<S::Ok, S::Error> {
            rfc3339::option::serialize(&at.map(whole), s)
        }

        pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
            d: D,
        ) -> Result<Option<OffsetDateTime>, D::Error> {
            rfc3339::option::deserialize(d)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_app_policy as shared;
    use serde_json::json;

    /// The document of S2 section 5, with the fields an app needs besides.
    fn document() -> Value {
        json!({
            "protocol": PROTOCOL,
            "gateway": "gtw_1",
            "version": 412,
            "localSeen": { "number": 17, "id": "lch_1" },
            "issuedAt": "2026-12-19T08:00:00Z",
            "staleAfter": "PT24H",
            "refuseAfter": "P30D",
            "workspace": "wks_1",
            "owner": "cp_1",
            "apps": [{
                "id": "app_notes",
                "environment": "production",
                "host": "notes.example.com",
                "route": { "inner": "notes.inner.test" },
                "access": {
                    "default": "members",
                    "publicRoutes": [{ "path": "/hooks/*", "methods": ["POST"], "tokenOnly": true }],
                    "roles": ["editor"],
                    "resourcePolicy": "same-origin",
                    "cors": "gateway",
                    "adminsMayOpen": false,
                },
                "signIn": { "mode": "headers", "headers": { "user": "X-User" } },
                "grants": [{ "subject": "grp_1", "role": "editor", "until": "2027-03-01T00:00:00Z" }],
                "closedPaths": ["/events"],
                "checkPaths": ["/healthz"],
                "state": "deploying",
                "mode": "readOnly",
                "until": "2026-12-20T00:00:00Z",
                "services": { "ai": {} },
            }],
            "people": [{ "id": "per_1", "status": "active", "groups": ["grp_1"] }],
            "groups": [{ "id": "grp_1", "name": "Editors", "claim": "editors" }],
            "limits": { "ai": 5 },
            "signIn": { "secondFactor": "admins" },
        })
    }

    #[test]
    fn the_document_comes_back_as_it_was_written() {
        let policy: Policy = serde_json::from_value(document()).unwrap();
        assert_eq!(policy.apps[0].access.default, DefaultAccess::Members);
        assert!(!policy.apps[0].access.admins_may_open);
        assert_eq!(serde_json::to_value(&policy).unwrap(), document());
    }

    /// Every field there is: without `..`, so a new one does not compile until it stands here too.
    fn everything() -> Policy {
        let at = |text: &str| {
            OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).unwrap()
        };
        let part = |name: &str| Map::from_iter([(name.to_owned(), json!({ "most": 5 }))]);
        Policy {
            protocol: PROTOCOL,
            gateway: "gtw_1".into(),
            version: 412,
            local_seen: Some(LocalChange {
                number: 17,
                id: "lch_1".into(),
            }),
            issued_at: at("2026-12-19T10:00:00.123456789+02:00"),
            stale_after: "PT24H".into(),
            refuse_after: "P30D".into(),
            workspace: "wks_1".into(),
            owner: "cp_1".into(),
            apps: vec![AppEntry {
                id: "app_notes".into(),
                environment: "preview:made-up".into(),
                host: "notes.example.com".into(),
                route: AppUpstream::Inner("notes.inner.test".into()),
                access: Access {
                    default: DefaultAccess::SignedIn,
                    public_routes: vec![PublicRoute {
                        path: "/hooks/*".into(),
                        methods: Some(vec!["POST".into()]),
                        token_only: true,
                    }],
                    roles: vec!["editor".into()],
                    foreign_origins: vec!["https://partner.example.org".into()],
                    frameable: vec!["https://frames.example.org".into()],
                    resource_policy: ResourcePolicy::CrossOrigin,
                    cors: AnsweredBy::App,
                    admins_may_open: false,
                },
                sign_in: AppSignIn {
                    mode: SignInMode::Headers,
                    headers: Some(SignInHeaders {
                        user: Some("X-User".into()),
                        email: Some("X-Email".into()),
                        name: Some("X-Name".into()),
                        roles: Some("X-Roles".into()),
                    }),
                },
                grants: vec![Grant {
                    subject: "source:src_1".into(),
                    role: "editor".into(),
                    mail_domain: Some("example.com".into()),
                    until: Some(at("2027-03-01T00:00:00.5Z")),
                }],
                closed_paths: vec!["/events".into()],
                check_paths: vec!["/healthz".into()],
                state: Some(crate::AppState::NeedsSetup),
                mode: Some(AppMode::ReadOnly),
                until: Some(at("2026-12-20T00:00:00.000000001Z")),
                services: part("ai"),
            }],
            people: vec![Person {
                id: "per_1".into(),
                status: PersonStatus::Active,
                groups: vec!["grp_1".into(), "members".into()],
            }],
            groups: vec![Group {
                id: "grp_1".into(),
                name: "Editors".into(),
                claim: Some("editors".into()),
            }],
            limits: part("ai"),
            sign_in: SignInRules {
                lifetimes: Lifetimes {
                    home: Some("P14D".into()),
                    app: Some("P2D".into()),
                    admin: Some("PT12H".into()),
                    fresh: Some("PT5M".into()),
                },
                second_factor: Some(SecondFactor::Everyone),
                fail_closed: true,
            },
        }
    }

    /// These types write the document and the shared crate reads it at the gateway: two descriptions of one
    /// thing. What one of them does not know, the other may not write.
    #[test]
    fn the_shared_crate_reads_what_is_written_here() {
        let written = serde_json::to_value(everything()).unwrap();
        // Neither side judges `limits` and `services` yet.
        let knows: shared::KnowsBlock<'_> = &|_, _| true;
        shared::check_policy(&written, Some(knows)).unwrap();
        let read: shared::PolicyDocument = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), written);

        names_every_field(read);
    }

    /// The other way: nothing that the shared crate knows is missing above. Again without `..`.
    fn names_every_field(document: shared::PolicyDocument) {
        let shared::PolicyDocument {
            protocol: _,
            gateway: _,
            version: _,
            issued_at,
            stale_after: _,
            refuse_after: _,
            workspace: _,
            owner: _,
            apps,
            people,
            groups,
            local_seen: Some(shared::LocalSeen { number: 17, id: _ }),
            sign_in:
                Some(shared::PolicySignIn {
                    lifetimes:
                        Some(shared::Lifetimes {
                            home: Some(_),
                            app: Some(_),
                            admin: Some(_),
                            fresh: Some(_),
                        }),
                    second_factor: Some(shared::SecondFactor::Everyone),
                    fail_closed: Some(true),
                }),
            limits: Some(_),
        } = document
        else {
            panic!("a field of the document is not written here")
        };
        assert_eq!(issued_at, "2026-12-19T08:00:00Z", "whole seconds, UTC");
        let [
            shared::PolicyPerson {
                id: _,
                status: _,
                groups: _,
            },
        ] = &people[..]
        else {
            panic!("a field of the person is not written here")
        };
        let [
            shared::PolicyGroup {
                id: _,
                name: _,
                claim: Some(_),
            },
        ] = &groups[..]
        else {
            panic!("a field of the group is not written here")
        };
        names_every_field_of_an_app(&apps);
    }

    fn names_every_field_of_an_app(apps: &[shared::PolicyApp]) {
        let [
            shared::PolicyApp {
                id: _,
                environment: _,
                host: _,
                route: shared::AppRoute::Inner(_),
                access:
                    shared::PolicyAccess {
                        default: shared::PolicyDefault::SignedIn,
                        public_routes,
                        roles: _,
                        foreign_origins: Some(_),
                        frameable: Some(_),
                        resource_policy: Some(shared::ResourcePolicy::CrossOrigin),
                        cors: Some(shared::PolicyCors::App),
                        admins_may_open: Some(false),
                    },
                grants,
                sign_in:
                    Some(shared::AppSignIn {
                        mode: shared::SignInMode::Headers,
                        headers:
                            Some(shared::HeaderNames {
                                user: Some(_),
                                email: Some(_),
                                name: Some(_),
                                roles: Some(_),
                            }),
                    }),
                closed_paths: Some(_),
                check_paths: Some(_),
                state: Some(shared::PolicyState::NeedsSetup),
                mode: Some(shared::PolicyMode::ReadOnly),
                until: Some(until),
                services: Some(_),
            },
        ] = apps
        else {
            panic!("a field of the app is not written here")
        };
        assert_eq!(until, "2026-12-20T00:00:00Z");
        let [
            shared::PolicyRoute {
                path: _,
                methods: Some(_),
                token_only: Some(true),
            },
        ] = &public_routes[..]
        else {
            panic!("a field of the route is not written here")
        };
        let [
            shared::PolicyGrant {
                subject: _,
                role: _,
                mail_domain: Some(_),
                until: Some(_),
            },
        ] = &grants[..]
        else {
            panic!("a field of the grant is not written here")
        };
    }

    /// The same for a document with nothing that may be left out, and for every word with a choice.
    #[test]
    fn the_shared_crate_reads_the_shortest_and_every_word() {
        let mut policy = everything();
        policy.local_seen = None;
        policy.limits.clear();
        policy.sign_in = SignInRules::default();
        let app = &mut policy.apps[0];
        (app.state, app.mode, app.until) = (None, None, None);
        app.access = Access::default();
        app.sign_in = AppSignIn::default();
        app.grants.clear();
        app.closed_paths.clear();
        app.check_paths.clear();
        app.services.clear();
        let reads = |policy: &Policy| {
            let written = serde_json::to_value(policy).unwrap();
            shared::check_policy(&written, None).map_err(|problem| (problem, written))
        };
        reads(&policy).unwrap();
        let written = serde_json::to_value(&policy).unwrap();
        assert_eq!(
            written.pointer("/apps/0/mode"),
            None,
            "S2 has one word for it"
        );

        let app = &policy.apps[0];
        let mut apps = Vec::new();
        for route in [
            AppUpstream::Service("http://notes.default:8080".into()),
            AppUpstream::Binding("APP_NOTES".into()),
            AppUpstream::Port(43_117),
        ] {
            apps.push(AppEntry {
                route,
                ..app.clone()
            });
        }
        for default in [
            DefaultAccess::Invited,
            DefaultAccess::Members,
            DefaultAccess::Public,
        ] {
            let mut app = app.clone();
            app.access.default = default;
            apps.push(app);
        }
        for mode in [SignInMode::Identity, SignInMode::Oidc, SignInMode::Own] {
            let mut app = app.clone();
            app.sign_in.mode = mode;
            apps.push(app);
        }
        for app in apps {
            policy.apps[0] = app;
            reads(&policy).unwrap();
        }
        for status in [PersonStatus::Paused, PersonStatus::Removed] {
            policy.people[0].status = status;
            reads(&policy).unwrap();
        }
        for factor in [SecondFactor::Off, SecondFactor::Admins] {
            policy.sign_in.second_factor = Some(factor);
            reads(&policy).unwrap();
        }
    }

    /// What a short document leaves out gets the narrow value.
    #[test]
    fn what_is_left_out_opens_nothing() {
        let access: Access = serde_json::from_value(json!({})).unwrap();
        assert_eq!(access, Access::default());
        assert_eq!(access.default, DefaultAccess::Members);
        assert!(access.public_routes.is_empty() && access.foreign_origins.is_empty());
        assert_eq!(access.cors, AnsweredBy::Gateway);
        assert_eq!(AppSignIn::default().mode, SignInMode::Identity);
    }

    /// A field only one side knows is refused in every object of the document: a right must never
    /// vanish without a word.
    #[test]
    fn an_unknown_field_is_refused_everywhere() {
        for at in [
            "",
            "/localSeen",
            "/signIn",
            "/apps/0",
            "/apps/0/access",
            "/apps/0/access/publicRoutes/0",
            "/apps/0/signIn",
            "/apps/0/signIn/headers",
            "/apps/0/grants/0",
            "/people/0",
            "/groups/0",
        ] {
            let mut changed = document();
            changed.pointer_mut(at).unwrap()["unheardOf"] = json!(true);
            let refused = serde_json::from_value::<Policy>(changed).unwrap_err();
            assert!(refused.to_string().contains("unheardOf"), "{at}: {refused}");
        }
    }

    #[test]
    fn the_defaults_are_ordered_from_few_to_everybody() {
        use DefaultAccess::{Invited, Members, Public, SignedIn};
        assert!(Invited < Members && Members < SignedIn && SignedIn < Public);
        assert_eq!(serde_json::to_value(SignedIn).unwrap(), "signed-in");
    }

    #[test]
    fn a_subject_of_an_unknown_kind_is_nobody() {
        for (text, wanted) in [
            ("per_1", Some(Subject::Person("per_1"))),
            ("grp_1", Some(Subject::Group("grp_1"))),
            ("admins", Some(Subject::Admins)),
            ("members", Some(Subject::Members)),
            ("source:src_1", Some(Subject::Source("src_1"))),
            ("app:app_1", Some(Subject::App("app_1"))),
            ("agt_1", Some(Subject::Agent("agt_1"))),
            ("svc_1", Some(Subject::Service("svc_1"))),
            ("app_1", None),
            ("per_", None),
            ("source:", None),
            ("everyone", None),
            ("Members", None),
            ("", None),
        ] {
            assert_eq!(Subject::parse(text), wanted, "{text:?}");
        }
    }

    #[test]
    fn a_summary_names_each_subject_once() {
        let grant = |subject: &str, role: &str| Grant {
            subject: subject.into(),
            role: role.into(),
            mail_domain: None,
            until: None,
        };
        let grants = [
            grant("grp_1", "editor"),
            grant("per_1", "user"),
            grant("grp_1", "admin"),
        ];
        let summary = AccessSummary::of(&[], &grants);
        assert_eq!(summary.granted, ["grp_1", "per_1"]);
    }

    /// Every field with which an app opens itself is a right with a sentence of its own.
    #[test]
    fn a_summary_says_everything_that_opens_the_app() {
        use ever_app_spec::RightKind::{
            Access as MayOpen, AdminsMayOpen, AppCors, CrossOrigin, ForeignOrigin, FrameOrigin,
            PublicRoute as Public, TokenRoute,
        };
        let route = |path: &str, token_only| PublicRoute {
            path: path.into(),
            methods: None,
            token_only,
        };
        // A new field of the access has to be written here, so somebody decides whether it opens something.
        let access = Access {
            default: DefaultAccess::Public,
            public_routes: vec![route("/share/*", false), route("/hooks/*", true)],
            roles: vec!["editor".into()],
            foreign_origins: vec!["https://partner.example.org".into()],
            frameable: vec!["https://frames.example.org".into()],
            resource_policy: ResourcePolicy::CrossOrigin,
            cors: AnsweredBy::App,
            admins_may_open: true,
        };
        let document = json!({
            "apiVersion": "works.ever.co/v1", "kind": "Work",
            "spec": { "appSpecVersion": 2, "access": access },
        });
        let rights = ever_app_spec::rights_of(&document, ever_app_spec::AppPlace::default());
        let kinds: Vec<_> = rights.iter().map(|right| right.kind).collect();
        assert_eq!(
            kinds,
            [
                MayOpen,
                AdminsMayOpen,
                Public,
                TokenRoute,
                ForeignOrigin,
                FrameOrigin,
                CrossOrigin,
                AppCors
            ]
        );
        let mut sentences = AccessSummary::of(&rights, &[]).rights;
        assert_eq!(sentences.len(), 8);
        sentences.sort();
        sentences.dedup();
        assert_eq!(sentences.len(), 8, "{sentences:?}");
    }

    /// No list of methods and an empty one are two things: an empty one that got lost would open the path
    /// for everybody who reads.
    #[test]
    fn an_empty_list_of_methods_stays_one() {
        for text in [
            json!({ "path": "/a", "methods": [] }),
            json!({ "path": "/a" }),
            json!({ "path": "/a", "methods": ["GET", "POST"] }),
        ] {
            let route: PublicRoute = serde_json::from_value(text.clone()).unwrap();
            assert_eq!(serde_json::to_value(&route).unwrap(), text);
            let shared: shared::PolicyRoute = serde_json::from_value(text.clone()).unwrap();
            assert_eq!(shared.methods, route.methods);
        }
    }
}
