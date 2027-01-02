//! What the core asks of the policy in force (S2 section 5). `document.rs` takes the document itself; a
//! [`Policy`] is the result, whole and checked. A request keeps the one it started with.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::io::Millis;

/// The policy in force.
pub trait Policy: Send + Sync {
    /// What is at a host in normal form.
    fn place(&self, host: &str, now: Millis) -> Place;
    /// Whether apps can be opened at all. A workspace may want that they close when the document is too old
    /// (`failClosed`).
    fn is_open(&self, now: Millis) -> bool;
    /// Whether this person may come in at all.
    fn is_active(&self, person: &str) -> bool;
    /// Whether this person is an administrator of the workspace.
    fn is_admin(&self, person: &str) -> bool;
    /// What a person may do at an app: the sum of all grants that fit now. `None`: the person may not open
    /// it. No role: they may enter like any visitor, and the app is not told who they are.
    fn rights(&self, app: &App, person: &Person, now: Millis) -> Option<Rights>;
    /// Whether another app of this gateway, by its host, has a grant to `app` now. `None`: no app is there.
    fn peer(&self, app: &App, host: &str, now: Millis) -> Option<bool>;
    /// Whether any other app has a grant to `app` now.
    fn has_peer(&self, app: &App, now: Millis) -> bool;
    /// Whether only reads pass at `app` now.
    fn is_read_only(&self, app: &App, now: Millis) -> bool;
    /// How long sign-ins last here.
    fn lifetimes(&self) -> Lifetimes;
}

/// The rights of a person whom an app is told about. Somebody without a role is a visitor, also when the
/// session knows them (S2 section 5).
pub(crate) fn rights_of(
    policy: &dyn Policy,
    app: &App,
    person: &Person,
    now: Millis,
) -> Option<Rights> {
    let rights = policy.rights(app, person, now);
    rights.filter(|rights| !rights.roles.is_empty())
}

/// What a person may do at an app.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rights {
    /// `user`, and the roles of the grants.
    pub roles: Vec<String>,
    /// `admin` comes from the group `admins` and from no grant. The audit list says so.
    pub admin_by_group: bool,
}

/// What is at a host.
#[derive(Debug, Clone)]
pub enum Place {
    /// An app.
    App(Arc<App>),
    /// An app that has this host no longer; it is at another one (decision 32).
    Moved {
        /// The new host.
        host: String,
    },
    /// An app that has this host no longer, and whose new one is still kept for another app. It is closed here,
    /// whoever asks (S2 section 6). The app comes with the host that was asked for.
    Closed(Arc<App>),
    /// An app that was deleted.
    Gone,
    /// Nothing the gateway knows.
    Nowhere,
}

/// One app in one environment, as a request needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct App {
    /// `app_…`
    pub id: String,
    /// The environment; a preview's is `preview:<name>`.
    pub environment: String,
    /// Its exact host.
    pub host: String,
    /// Where it is.
    pub to: Upstream,
    /// Anybody may open it.
    pub everybody: bool,
    /// The public routes.
    pub public_routes: Vec<PublicRoute>,
    /// Paths that only the gateway calls.
    pub closed_paths: Vec<String>,
    /// Origins of other sites whose pages may call it.
    pub foreign_origins: Vec<String>,
    /// Origins that may show it in a frame.
    pub frameable: Vec<String>,
    /// Whether any page may load its files.
    pub cross_origin_files: bool,
    /// Whether it answers a browser's question before a request from another origin itself.
    pub answers_preflight: bool,
    /// The plain fields it reads (mode `headers`).
    pub plain: PlainFields,
    /// What the control plane said about it last.
    pub state: AppState,
}

/// Where an app is, seen from its gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Upstream {
    /// At the edge, for an app that runs elsewhere: a host that only the gateway reaches.
    Inner(String),
    /// In a cluster: the app's service, `http://<name>.<namespace>:<port>`.
    Service(String),
    /// At the edge: the binding to the app's worker.
    Binding(String),
    /// On a node or on a person's computer: the app's port.
    Port(u16),
}

impl Default for Upstream {
    fn default() -> Self {
        Self::Inner(String::new())
    }
}

/// A path anybody may call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct PublicRoute {
    /// An exact path, or a prefix that ends in `/*`.
    pub path: String,
    /// The methods. Without a list they are `GET` and `HEAD`; an empty list lets nothing through.
    pub methods: Option<Vec<String>>,
    /// No session is looked at, the app checks the caller.
    pub token_only: bool,
}

/// The names of the plain fields of mode `headers`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlainFields {
    /// The person's id.
    pub user: Option<String>,
    /// The address.
    pub email: Option<String>,
    /// The name.
    pub name: Option<String>,
    /// The roles, separated by commas.
    pub roles: Option<String>,
}

impl PlainFields {
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        [&self.user, &self.email, &self.name, &self.roles]
            .into_iter()
            .filter_map(Option::as_deref)
    }
}

/// What the control plane said about an app (decision 57).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppState {
    /// Nothing, or that it runs.
    #[default]
    Ready,
    /// It starts.
    Deploying,
    /// A required setting is missing.
    NeedsSetup,
    /// Paused or off.
    Closed,
    /// Removed.
    Removed,
}

/// A person, as their sign-in described them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Person {
    /// `per_…`
    pub id: String,
    /// The source they signed in through.
    pub source: String,
    /// The address, when the source named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Whether the source states that the address is theirs.
    pub email_verified: bool,
    /// The name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The address of a picture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    /// The names of groups that the source stated, see [`Person::state_groups`]. For the policy only: no app
    /// is told them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stated_groups: Vec<String>,
}

impl Person {
    /// Keeps the names of groups that the source stated at this sign-in (S2 section 5): none when the owner
    /// does not trust the source for groups, because anybody who runs a source can call a group there what
    /// they like. The names are kept and not our groups, so a change of the policy counts at once.
    pub fn state_groups(&mut self, names: Vec<String>, trusted: bool) {
        let fits = |name: &String| name.chars().nth(GROUP_NAME).is_none();
        let names = names.into_iter().filter(|_| trusted).filter(fits);
        self.stated_groups = names.take(GROUPS).collect();
    }
}

/// The most groups that one sign-in keeps, and the most characters of a name.
const GROUPS: usize = 200;
const GROUP_NAME: usize = 256;

/// How long sign-ins last (S2 section 3), in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetimes {
    /// The home, without use.
    pub home: Millis,
    /// An app, without use.
    pub app: Millis,
    /// Administration, since the sign-in.
    pub admin: Millis,
    /// Dangerous actions, since the sign-in.
    pub fresh: Millis,
}

impl Default for Lifetimes {
    fn default() -> Self {
        Self {
            home: 30 * 86_400_000,
            app: 7 * 86_400_000,
            admin: 86_400_000,
            fresh: 600_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_come_from_a_trusted_source_only_and_have_limits() {
        let mut person = Person::default();
        person.state_groups(vec!["editors".into()], false);
        assert_eq!(person.stated_groups, [] as [String; 0]);
        let longest = "\u{e9}".repeat(256);
        let names = vec![longest.clone(), "x".repeat(257), "editors".into()];
        person.state_groups(names, true);
        assert_eq!(person.stated_groups, [longest, "editors".into()]);
        person.state_groups((0..300).map(|n| n.to_string()).collect(), true);
        assert_eq!(person.stated_groups.len(), 200);
        person.state_groups(vec!["editors".into()], false);
        assert!(person.stated_groups.is_empty(), "nothing stays from before");
    }
}
