//! `discovery-fake` — the fixture source of discovery (spec 080 / H59): the second provider of
//! the source seam (constitution I), for tests, demos and the end-to-end suite.
//!
//! Registers only with `{"enabled": true}` (or `ONE_DISCOVERY_FAKE=1`); never in production by
//! accident. Its source kind is `fixture`. Each workspace sees:
//!
//! - the **configured places** (`"places": [{"id", "name", "fixture"}]`, a named fixture of
//!   [`fixtures`] each; default: one place `demo-server` with `small-server`);
//! - the **scripted places** a test set up through [`shared`]: a sequence of answers (an
//!   inventory, or a refusal), one per scan, the last one repeating, so a test drives a place
//!   through found → changed → gone → back.
//!
//! A scan only reads, as the contract says: the fixtures are data, and nothing is ever run.
//!
//! **Acting in place** works as a node's agent does, on fixture data: the place keeps the last
//! alias map it was handed ([`DiscoverySource::sync_aliases`]), less each entry it did not find
//! (dropped and named in its answer, the rest in force), and refuses every object that is not in
//! it; `status` answers the item's state as the place last reported it, `logs` a few
//! lines made from it, and `start`, `stop` and `restart` change the state the next scan reports
//! (a stack's containers with it). Everything the source was asked is recorded in order
//! ([`Fake::seen`]), so the end-to-end tests drive verbs without a node.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod fixtures;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_discovery_api::adopt::log_lines;
use ever_one_discovery_api::inventory::rel;
use ever_one_discovery_api::{
    ActAnswer, Action, AliasMap, DiscoverySource, Inventory, LogsAnswer, RefusedAlias, ScanRequest,
    SourceError, SourceRef, Sources, State as ItemState, StatusAnswer, Synced, Verb,
};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use serde::Deserialize;
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("discovery-fake"),
    name: "Fixture discovery source",
    version: "0.1.0",
    description: "Fixture inventories as a discovery source, for tests and demos (opt-in).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_DISCOVERY_FAKE"],
    storage: &[],
};

/// The source kind.
pub const KIND: &str = "fixture";

/// One answer a scripted place gives to a scan.
#[derive(Debug, Clone)]
pub enum Step {
    /// This inventory (validated by the platform as any other answer).
    Inventory(Box<Inventory>),
    /// The named fixture of [`fixtures::named`].
    Fixture(&'static str),
    /// This refusal.
    Fail(SourceError),
    /// The step, answered after this long (a slow place, to drop a request mid-scan).
    Slow(std::time::Duration, Box<Step>),
    /// The step, answered once the test opens the gate (or after [`Gate::LONGEST`], so a test
    /// that fails before it opens leaves nothing waiting for ever).
    Held(Gate, Box<Step>),
}

/// What a held step, listing or act waits for ([`Step::Held`], [`Fake::hold_lists`],
/// [`Fake::hold_acts`]): a test opens it when it has seen what it needed while the place was
/// still answering.
#[derive(Debug, Clone)]
pub struct Gate(Arc<tokio::sync::watch::Sender<bool>>);

impl Default for Gate {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::watch::Sender::new(false)))
    }
}

impl Gate {
    /// The longest a held step, listing or act waits.
    pub const LONGEST: Duration = Duration::from_mins(1);

    /// A closed gate.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the gate: what waits at it answers now, and anything held at it later at once.
    pub fn open(&self) {
        self.0.send_replace(true);
    }

    /// Whether something waits at the gate now (a held step, listing or act): the place was
    /// asked and has not answered. A test waits for this, not for a time, before it does what
    /// must happen while the place is still answering.
    #[must_use]
    pub fn waiting(&self) -> bool {
        self.0.receiver_count() > 0
    }

    /// Waits until the gate is open, or [`Gate::LONGEST`].
    async fn passed(&self) {
        let mut open = self.0.subscribe();
        let _ = tokio::time::timeout(Self::LONGEST, open.wait_for(|open| *open)).await;
    }
}

#[derive(Debug, Clone)]
struct Scripted {
    name: String,
    online: bool,
    steps: VecDeque<Step>,
}

/// One thing the fixture source was asked to do at a place, beyond a scan.
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    /// It was handed this alias map, under this plan, by this person.
    Aliases {
        /// The map.
        map: AliasMap,
        /// The plan it came with.
        plan: String,
        /// Who caused the new map.
        principal: Option<String>,
    },
    /// It was asked to carry this out.
    Act(Action),
}

/// A place of a workspace.
type At = (WorkspaceId, String);

#[derive(Debug, Default)]
struct State {
    scripted: BTreeMap<At, Scripted>,
    calls: BTreeMap<At, u64>,
    /// What each place was asked beyond scans, in order.
    seen: BTreeMap<At, Vec<Seen>>,
    /// The last alias map each place was handed.
    aliases: BTreeMap<At, AliasMap>,
    /// The inventory each place last answered.
    last: BTreeMap<At, Inventory>,
    /// The states verbs left items in, by item key: the next scan reports them.
    states: BTreeMap<At, BTreeMap<String, ItemState>>,
    /// The refusal every act and alias map of a place gets (a place gone offline).
    refuse: BTreeMap<At, SourceError>,
    /// The gate each act at a place waits at before it is carried out.
    held_acts: BTreeMap<At, Gate>,
    /// How long the next alias map handed to a place takes to land (once).
    slow_next_sync: BTreeMap<At, Duration>,
    /// How long listing a workspace's places takes.
    slow_lists: BTreeMap<WorkspaceId, Duration>,
    /// The gate listing a workspace's places waits at.
    held_lists: BTreeMap<WorkspaceId, Gate>,
    /// What each act with an idempotency key answered: the same key is answered again.
    answers: BTreeMap<(At, String), Value>,
}

/// The process's fixture places. Cloning shares them, so a test reaches the state of the source
/// every app of the process registered.
#[derive(Debug, Clone, Default)]
pub struct Fake {
    state: Arc<Mutex<State>>,
}

/// The process's one [`Fake`].
#[must_use]
pub fn shared() -> Fake {
    static FAKE: OnceLock<Fake> = OnceLock::new();
    FAKE.get_or_init(Fake::default).clone()
}

impl Fake {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Scripts the place `place` of `workspace`, shown as `name`: each scan takes the next step,
    /// and the last one answers every scan after it. Scripting a place again replaces its sequence
    /// (the count of [`Fake::calls`] stays).
    pub fn script(&self, workspace: WorkspaceId, place: &str, name: &str, steps: Vec<Step>) {
        self.lock().scripted.insert(
            (workspace, place.to_owned()),
            Scripted {
                name: name.to_owned(),
                online: true,
                steps: steps.into(),
            },
        );
    }

    /// Forgets a scripted place: it is no longer listed, and a scan of it is "no such place"
    /// (a server that was deleted). The count of [`Fake::calls`] stays.
    pub fn forget(&self, workspace: WorkspaceId, place: &str) {
        self.lock().scripted.remove(&(workspace, place.to_owned()));
    }

    /// Says whether a scripted place is listed as online (it still answers scans).
    pub fn set_online(&self, workspace: WorkspaceId, place: &str, online: bool) {
        if let Some(scripted) = self.lock().scripted.get_mut(&(workspace, place.to_owned())) {
            scripted.online = online;
        }
    }

    /// How many times the source was asked anything about the place (a scan or an act).
    #[must_use]
    pub fn calls(&self, workspace: WorkspaceId, place: &str) -> u64 {
        self.lock()
            .calls
            .get(&(workspace, place.to_owned()))
            .copied()
            .unwrap_or(0)
    }

    fn called(&self, workspace: WorkspaceId, place: &str) {
        *self
            .lock()
            .calls
            .entry((workspace, place.to_owned()))
            .or_default() += 1;
    }

    /// The next answer of a scripted place; `None` for a place that was not scripted.
    fn next(&self, workspace: WorkspaceId, place: &str) -> Option<Step> {
        let mut state = self.lock();
        let scripted = state.scripted.get_mut(&(workspace, place.to_owned()))?;
        if scripted.steps.len() > 1 {
            scripted.steps.pop_front()
        } else {
            scripted.steps.front().cloned()
        }
    }

    /// What the place was asked beyond scans (alias maps and verbs), in order.
    #[must_use]
    pub fn seen(&self, workspace: WorkspaceId, place: &str) -> Vec<Seen> {
        self.lock()
            .seen
            .get(&(workspace, place.to_owned()))
            .cloned()
            .unwrap_or_default()
    }

    /// The last alias map the place was handed.
    #[must_use]
    pub fn aliases(&self, workspace: WorkspaceId, place: &str) -> Option<AliasMap> {
        self.lock()
            .aliases
            .get(&(workspace, place.to_owned()))
            .cloned()
    }

    /// Makes every act and alias map of the place answer `refusal` (`None` lifts it): a place
    /// that went offline, say.
    pub fn refuse_acts(&self, workspace: WorkspaceId, place: &str, refusal: Option<SourceError>) {
        let key = (workspace, place.to_owned());
        let mut state = self.lock();
        match refusal {
            Some(e) => state.refuse.insert(key, e),
            None => state.refuse.remove(&key),
        };
    }

    /// Makes every act at the place wait at `gate` before it is carried out, until the test
    /// opens it (or [`Gate::LONGEST`]); `None` lifts it. [`Gate::waiting`] says when an act is
    /// held: the act reached the place, which has not answered.
    pub fn hold_acts(&self, workspace: WorkspaceId, place: &str, gate: Option<Gate>) {
        let key = (workspace, place.to_owned());
        let mut state = self.lock();
        match gate {
            Some(gate) => state.held_acts.insert(key, gate),
            None => state.held_acts.remove(&key),
        };
    }

    /// Makes every listing of `workspace`'s places wait at `gate`, until the test opens it (or
    /// [`Gate::LONGEST`]); `None` lifts it. [`Gate::waiting`] says when a listing is held: an
    /// adoption asks for its places' names in its own task, before it makes anything. The gate
    /// holds the listing, not its caller: an adoption stops waiting for names after 5 s (the
    /// discovery plugin's `PLACE_NAMES_TIMEOUT`) and names its places by their ids, so a test
    /// opens the gate well within that.
    pub fn hold_lists(&self, workspace: WorkspaceId, gate: Option<Gate>) {
        let mut state = self.lock();
        match gate {
            Some(gate) => state.held_lists.insert(workspace, gate),
            None => state.held_lists.remove(&workspace),
        };
    }

    /// Makes listing `workspace`'s places take `delay` (an adoption asks for its places' names
    /// before it makes anything); `None` lists at once again.
    pub fn slow_lists(&self, workspace: WorkspaceId, delay: Option<Duration>) {
        let mut state = self.lock();
        match delay {
            Some(delay) => state.slow_lists.insert(workspace, delay),
            None => state.slow_lists.remove(&workspace),
        };
    }

    /// Makes the next alias map handed to the place take `delay` to land.
    pub fn slow_next_sync(&self, workspace: WorkspaceId, place: &str, delay: Duration) {
        self.lock()
            .slow_next_sync
            .insert((workspace, place.to_owned()), delay);
    }

    /// Whether the delay [`Fake::slow_next_sync`] set is still waiting for a map to take it.
    #[must_use]
    pub fn slow_sync_pending(&self, workspace: WorkspaceId, place: &str) -> bool {
        self.lock()
            .slow_next_sync
            .contains_key(&(workspace, place.to_owned()))
    }

    fn saw(&self, workspace: WorkspaceId, place: &str, what: Seen) {
        self.lock()
            .seen
            .entry((workspace, place.to_owned()))
            .or_default()
            .push(what);
    }

    /// `inventory` with the states verbs left its items in (a stack's containers follow it), as
    /// the place reports it now; it is kept as the place's last answer.
    fn report(&self, workspace: WorkspaceId, place: &str, inventory: Inventory) -> Inventory {
        let key = (workspace, place.to_owned());
        let mut state = self.lock();
        let inventory = match state.states.get(&key).filter(|s| !s.is_empty()) {
            None => inventory,
            Some(states) => {
                let mut items = inventory.items;
                for item in &mut items {
                    let set = states.get(&item.key).or_else(|| {
                        item.linked(rel::PART_OF)
                            .find_map(|group| states.get(group))
                    });
                    if let Some(set) = set {
                        item.state = *set;
                    }
                }
                Inventory::assemble(
                    inventory.scanned_at_ms,
                    inventory.took_ms,
                    inventory.probes,
                    items,
                )
            }
        };
        state.last.insert(key, inventory.clone());
        inventory
    }
}

/// The fixture place's answer to a verb on `item` (as it last reported it).
fn carry_out(
    state: &mut State,
    place: &At,
    action: &Action,
) -> Result<serde_json::Value, SourceError> {
    let gone = || SourceError::Refused("the object is gone: scan again".into());
    let item = state
        .last
        .get(place)
        .and_then(|inventory| inventory.items.iter().find(|i| i.key == action.item))
        .cloned()
        .ok_or_else(gone)?;
    let now = state
        .states
        .get(place)
        .and_then(|s| s.get(&item.key))
        .copied()
        .unwrap_or(item.state);
    let to_json = |value: Result<serde_json::Value, serde_json::Error>| {
        value.map_err(|e| SourceError::Internal(e.to_string()))
    };
    let set = match action.verb {
        Verb::Status => return to_json(serde_json::to_value(StatusAnswer::of(now))),
        Verb::Logs => {
            let lines = log_lines(&action.args).map_err(|e| SourceError::Invalid(e.to_string()))?;
            let text = [
                format!("{} is {}", item.name, now.as_str()),
                format!("fixture log of {}", item.key),
            ];
            return to_json(serde_json::to_value(LogsAnswer::tail(text, lines)));
        }
        Verb::Start | Verb::Restart => ItemState::Running,
        Verb::Stop => ItemState::Stopped,
        other => {
            return Err(SourceError::Unsupported(format!(
                "the fixture source does not carry out `{}`",
                other.as_str()
            )));
        }
    };
    state
        .states
        .entry(place.clone())
        .or_default()
        .insert(item.key.clone(), set);
    to_json(serde_json::to_value(ActAnswer {
        state: set,
        members: Vec::new(),
    }))
}

/// A place every workspace sees.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Place {
    id: String,
    name: String,
    fixture: String,
}

/// The plugin's settings (key `discovery-fake`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_places")]
    places: Vec<Place>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            places: default_places(),
        }
    }
}

fn default_places() -> Vec<Place> {
    vec![Place {
        id: "demo-server".into(),
        name: "Demo server".into(),
        fixture: "small-server".into(),
    }]
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let parsed: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    for place in &parsed.places {
        if fixtures::named(&place.fixture).is_none() {
            return Err(PluginError::config(
                MANIFEST.id,
                format!(
                    "place `{}`: no fixture `{}` (known: {})",
                    place.id,
                    place.fixture,
                    fixtures::NAMES.join(", ")
                ),
            ));
        }
        if place.id.is_empty() || place.id.len() > 200 || place.name.is_empty() {
            return Err(PluginError::config(
                MANIFEST.id,
                "a place has an id (1 to 200 characters) and a name",
            ));
        }
    }
    Ok(parsed)
}

/// The `fixture` source.
#[derive(Debug, Clone)]
pub struct FixtureSource {
    fake: Fake,
    places: Arc<Vec<Place>>,
}

impl FixtureSource {
    /// A source over `fake` with the configured places of `config` (the plugin's settings).
    ///
    /// # Errors
    /// [`PluginError::Config`] for a malformed configuration.
    pub fn new(fake: Fake, config: &Value) -> PluginResult<Self> {
        Ok(Self {
            fake,
            places: Arc::new(settings(config)?.places),
        })
    }
}

#[async_trait]
impl DiscoverySource for FixtureSource {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn title(&self) -> &'static str {
        "Fixtures"
    }

    async fn list(&self, workspace: WorkspaceId) -> Result<Vec<SourceRef>, SourceError> {
        let delay = self.fake.lock().slow_lists.get(&workspace).copied();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let held = self.fake.lock().held_lists.get(&workspace).cloned();
        if let Some(gate) = held {
            gate.passed().await;
        }
        let state = self.fake.lock();
        let mut out: Vec<SourceRef> = state
            .scripted
            .iter()
            .filter(|((ws, _), _)| *ws == workspace)
            .map(|((_, id), place)| SourceRef {
                kind: KIND.into(),
                id: id.clone(),
                name: place.name.clone(),
                online: place.online,
                detail: "scripted".into(),
            })
            .collect();
        for place in self.places.iter() {
            if !out.iter().any(|r| r.id == place.id) {
                out.push(SourceRef {
                    kind: KIND.into(),
                    id: place.id.clone(),
                    name: place.name.clone(),
                    online: true,
                    detail: format!("fixture {}", place.fixture),
                });
            }
        }
        Ok(out)
    }

    async fn scan(
        &self,
        workspace: WorkspaceId,
        id: &str,
        _request: &ScanRequest,
    ) -> Result<Inventory, SourceError> {
        let step = if let Some(step) = self.fake.next(workspace, id) {
            step
        } else {
            let place = self
                .places
                .iter()
                .find(|p| p.id == id)
                .ok_or(SourceError::NotFound)?;
            let fixture = fixtures::named(&place.fixture)
                .ok_or_else(|| SourceError::Internal("unknown fixture".into()))?;
            Step::Inventory(Box::new(fixture))
        };
        self.fake.called(workspace, id);
        let mut step = step;
        let step = loop {
            step = match step {
                Step::Slow(delay, inner) => {
                    tokio::time::sleep(delay).await;
                    *inner
                }
                Step::Held(gate, inner) => {
                    gate.passed().await;
                    *inner
                }
                answered => break answered,
            };
        };
        let inventory = match step {
            Step::Inventory(inventory) => *inventory,
            Step::Fixture(name) => fixtures::named(name)
                .ok_or_else(|| SourceError::Internal(format!("no fixture `{name}`")))?,
            Step::Fail(e) => return Err(e),
            Step::Slow(..) | Step::Held(..) => {
                return Err(SourceError::Internal("a slow step stays slow".into()));
            }
        };
        Ok(self.fake.report(workspace, id, inventory))
    }

    fn verbs(&self, kind: &str) -> Vec<Verb> {
        // What a fixture place pretends to carry out: enough for plans to show a source that
        // can do some of a kind's verbs and not others (no `reload`, no `exec`).
        match kind {
            "container" | "stack" | "unit" => vec![
                Verb::Status,
                Verb::Logs,
                Verb::Start,
                Verb::Stop,
                Verb::Restart,
            ],
            _ => vec![Verb::Status],
        }
    }

    async fn act(
        &self,
        workspace: WorkspaceId,
        id: &str,
        action: &Action,
    ) -> Result<Value, SourceError> {
        if !self.has(workspace, id) {
            return Err(SourceError::NotFound);
        }
        self.fake.called(workspace, id);
        self.fake.saw(workspace, id, Seen::Act(action.clone()));
        let at = (workspace, id.to_owned());
        let held = self.fake.lock().held_acts.get(&at).cloned();
        if let Some(gate) = held {
            gate.passed().await;
        }
        let mut state = self.fake.lock();
        if let Some(refusal) = state.refuse.get(&at) {
            return Err(refusal.clone());
        }
        // As a node's agent: the same key is the same act, answered from the record.
        if let Some(key) = &action.key
            && let Some(answer) = state.answers.get(&(at.clone(), key.clone()))
        {
            return Ok(answer.clone());
        }
        // As a node's agent: only an object of the last alias map is acted on.
        let adopted = state
            .aliases
            .get(&at)
            .and_then(|map| map.lookup(&action.resource));
        if adopted.is_none() {
            return Err(SourceError::Refused("this object was not adopted".into()));
        }
        let answer = carry_out(&mut state, &at, action)?;
        if let Some(key) = &action.key {
            state.answers.insert((at, key.clone()), answer.clone());
        }
        Ok(answer)
    }

    async fn sync_aliases(
        &self,
        workspace: WorkspaceId,
        id: &str,
        aliases: &AliasMap,
        plan: &str,
        principal: Option<&str>,
    ) -> Result<Synced, SourceError> {
        if !self.has(workspace, id) {
            return Err(SourceError::NotFound);
        }
        let at = (workspace, id.to_owned());
        let slow = self.fake.lock().slow_next_sync.remove(&at);
        if let Some(delay) = slow {
            tokio::time::sleep(delay).await;
        }
        self.fake.saw(
            workspace,
            id,
            Seen::Aliases {
                map: aliases.clone(),
                plan: plan.to_owned(),
                principal: principal.map(str::to_owned),
            },
        );
        let mut state = self.fake.lock();
        // A map replaces the whole; it is never "unconfirmed" (a node takes that as offline).
        if let Some(refusal) = state
            .refuse
            .get(&at)
            .filter(|e| !matches!(e, SourceError::Unconfirmed(_)))
        {
            return Err(refusal.clone());
        }
        // As a node's agent: a map names only what the place found; an entry it did not find is
        // dropped and named, and the rest of the map is in force.
        let mut kept = aliases.aliases.clone();
        let mut refused = Vec::new();
        if let Some(found) = state.last.get(&at) {
            let keys: std::collections::HashSet<&str> =
                found.items.iter().map(|item| item.key.as_str()).collect();
            kept.retain(|alias| {
                let seen = alias.key().is_some_and(|key| keys.contains(key.as_str()));
                if !seen {
                    refused.push(RefusedAlias {
                        resource: alias.resource.clone(),
                        why: format!(
                            "{}:{} is not among what this place found",
                            alias.kind, alias.native
                        ),
                    });
                }
                seen
            });
        }
        let kept = AliasMap::new(kept).map_err(|e| SourceError::Internal(e.to_string()))?;
        state.aliases.insert(at, kept);
        // A fixture place's verbs are the source's own: it offers nothing of its own.
        Ok(Synced {
            refused,
            offer: None,
        })
    }
}

impl FixtureSource {
    /// Whether `workspace` has the place `id` (scripted for it, or configured for everyone).
    fn has(&self, workspace: WorkspaceId, id: &str) -> bool {
        self.fake
            .lock()
            .scripted
            .contains_key(&(workspace, id.to_owned()))
            || self.places.iter().any(|p| p.id == id)
    }
}

/// The plugin.
#[derive(Default)]
pub struct FakeDiscoveryPlugin;

impl FakeDiscoveryPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for FakeDiscoveryPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = settings(cx.config())?.enabled
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_DISCOVERY_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(
            cx.resources(),
            MANIFEST.id,
            "ONE_DISCOVERY_FAKE",
        )?;
        let source = FixtureSource::new(shared(), cx.config())?;
        cx.resources()
            .require::<Sources>(MANIFEST.id)?
            .register(Arc::new(source));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_discovery_api::{DiscoverySource, ScanRequest, SourceError};
    use serde_json::json;

    use super::{Fake, FixtureSource, Step, fixtures};

    #[tokio::test]
    async fn a_script_answers_in_order_and_its_last_step_repeats() {
        let fake = Fake::default();
        let source = FixtureSource::new(fake.clone(), &json!({ "places": [] })).unwrap();
        let ws = WorkspaceId::new();
        let other = WorkspaceId::new();
        fake.script(
            ws,
            "box",
            "Box",
            vec![
                Step::Fixture("small-server"),
                Step::Fail(SourceError::Offline("agent".into())),
                Step::Fixture("empty"),
            ],
        );
        let req = ScanRequest::default();
        assert_eq!(
            source.scan(ws, "box", &req).await.unwrap().items.len(),
            fixtures::named("small-server").unwrap().items.len()
        );
        assert!(matches!(
            source.scan(ws, "box", &req).await,
            Err(SourceError::Offline(_))
        ));
        assert_eq!(
            source.scan(ws, "box", &req).await.unwrap().items,
            Vec::<ever_one_discovery_api::Item>::new()
        );
        assert!(
            source.scan(ws, "box", &req).await.unwrap().items.is_empty(),
            "the last step repeats"
        );
        assert_eq!(fake.calls(ws, "box"), 4);
        // Another workspace does not have this place.
        assert_eq!(
            source.scan(other, "box", &req).await,
            Err(SourceError::NotFound)
        );
        assert_eq!(fake.calls(other, "box"), 0);
        let listed = source.list(ws).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            source.list(other).await.unwrap(),
            Vec::<ever_one_discovery_api::SourceRef>::new()
        );
    }

    /// A held step answers when the test opens its gate, at once, not after a time.
    #[tokio::test]
    async fn a_held_step_answers_only_once_its_gate_is_open() {
        let fake = Fake::default();
        let source = FixtureSource::new(fake.clone(), &json!({ "places": [] })).unwrap();
        let ws = WorkspaceId::new();
        let gate = super::Gate::new();
        fake.script(
            ws,
            "box",
            "Box",
            vec![Step::Held(
                gate.clone(),
                Box::new(Step::Fixture("small-server")),
            )],
        );
        let req = ScanRequest::default();
        let scan = source.scan(ws, "box", &req);
        tokio::pin!(scan);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut scan)
                .await
                .is_err(),
            "still held"
        );
        assert_eq!(fake.calls(ws, "box"), 1, "the source was asked");
        gate.open();
        let scanned = tokio::time::timeout(std::time::Duration::from_secs(1), scan)
            .await
            .expect("answered at once when the gate opened, not after its longest wait");
        assert_eq!(
            scanned.unwrap().items.len(),
            fixtures::named("small-server").unwrap().items.len()
        );
    }

    /// A gate opened before anything reaches it lets a step or a listing held at it later
    /// through at once, as [`super::Gate::open`] says.
    #[tokio::test]
    async fn a_gate_opened_first_lets_what_comes_later_through_at_once() {
        let fake = Fake::default();
        let source = FixtureSource::new(fake.clone(), &json!({ "places": [] })).unwrap();
        let ws = WorkspaceId::new();
        let gate = super::Gate::new();
        gate.open();
        fake.script(
            ws,
            "box",
            "Box",
            vec![Step::Held(
                gate.clone(),
                Box::new(Step::Fixture("small-server")),
            )],
        );
        fake.hold_lists(ws, Some(gate.clone()));
        let at_once = std::time::Duration::from_secs(1);
        let listed = tokio::time::timeout(at_once, source.list(ws))
            .await
            .expect("a listing held at an open gate answers at once");
        assert_eq!(listed.unwrap().len(), 1);
        let scanned =
            tokio::time::timeout(at_once, source.scan(ws, "box", &ScanRequest::default()))
                .await
                .expect("a step held at an open gate answers at once");
        assert!(scanned.is_ok());
        assert!(!gate.waiting(), "nothing waits at an open gate");
    }

    /// A listing held at a gate says it waits there and answers once the gate opens; a lifted
    /// hold lists at once, well within the gate's longest wait (the end-to-end tests' sync
    /// point).
    #[tokio::test]
    async fn a_held_listing_waits_at_its_gate_and_says_so() {
        let fake = Fake::default();
        let source = FixtureSource::new(fake.clone(), &json!({ "places": [] })).unwrap();
        let ws = WorkspaceId::new();
        fake.script(ws, "box", "Box", vec![Step::Fixture("small-server")]);
        let gate = super::Gate::new();
        assert!(!gate.waiting(), "nothing waits yet");
        fake.hold_lists(ws, Some(gate.clone()));
        let list = source.list(ws);
        tokio::pin!(list);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut list)
                .await
                .is_err(),
            "still held"
        );
        assert!(gate.waiting(), "the listing waits at the gate");
        gate.open();
        let opened = tokio::time::timeout(std::time::Duration::from_secs(1), list)
            .await
            .expect("answered at once when the gate opened, not after its longest wait");
        assert_eq!(opened.unwrap().len(), 1);
        assert!(!gate.waiting(), "nothing waits once it answered");
        fake.hold_lists(ws, Some(super::Gate::new()));
        fake.hold_lists(ws, None);
        let lifted = tokio::time::timeout(std::time::Duration::from_secs(1), source.list(ws))
            .await
            .expect("a lifted hold lists at once, not after the gate's longest wait");
        assert_eq!(lifted.unwrap().len(), 1);
    }

    /// An act held at a gate says it waits there, after the place was asked, and is carried out
    /// only once the gate opens: a scan while it is held still finds the stack running. A lifted
    /// hold acts at once (the end-to-end act
    /// test's sync point, here without a database).
    #[tokio::test]
    async fn a_held_act_waits_at_its_gate_and_says_so() {
        use ever_one_discovery_api::{Action, Alias, AliasMap, Inventory, State, Verb};
        use serde_json::Value;

        use super::Seen;

        let fake = Fake::default();
        let source = FixtureSource::new(fake.clone(), &json!({ "places": [] })).unwrap();
        let ws = WorkspaceId::new();
        fake.script(ws, "box", "Box", vec![Step::Fixture("small-server")]);
        let req = ScanRequest::default();
        let shop_state = |inventory: &Inventory| {
            inventory
                .items
                .iter()
                .find(|i| i.key == "stack:shop")
                .unwrap()
                .state
        };
        assert_eq!(
            shop_state(&source.scan(ws, "box", &req).await.unwrap()),
            State::Running
        );
        let map = AliasMap::new(vec![Alias {
            resource: "adp_stack".into(),
            kind: "stack".into(),
            native: "shop".into(),
        }])
        .unwrap();
        source
            .sync_aliases(ws, "box", &map, "adp_stack", None)
            .await
            .unwrap();
        let on = |verb: Verb| {
            Action::new("stack:shop", verb, Value::Null)
                .with_resource("adp_stack")
                .with_plan("adp_stack")
        };
        let stop = on(Verb::Stop);
        let gate = super::Gate::new();
        assert!(!gate.waiting(), "nothing waits yet");
        fake.hold_acts(ws, "box", Some(gate.clone()));
        let act = source.act(ws, "box", &stop);
        tokio::pin!(act);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut act)
                .await
                .is_err(),
            "still held"
        );
        assert!(gate.waiting(), "the act waits at the gate");
        assert_eq!(
            fake.seen(ws, "box").last(),
            Some(&Seen::Act(stop.clone())),
            "the place was asked"
        );
        assert_eq!(
            shop_state(&source.scan(ws, "box", &req).await.unwrap()),
            State::Running,
            "nothing is carried out while the act is held"
        );
        gate.open();
        let answered = tokio::time::timeout(std::time::Duration::from_secs(1), act)
            .await
            .expect("answered at once when the gate opened, not after its longest wait");
        assert_eq!(answered.unwrap(), json!({ "state": "stopped" }));
        assert_eq!(
            shop_state(&source.scan(ws, "box", &req).await.unwrap()),
            State::Stopped,
            "carried out once the gate opened"
        );
        assert!(!gate.waiting(), "nothing waits once it answered");
        fake.hold_acts(ws, "box", Some(super::Gate::new()));
        fake.hold_acts(ws, "box", None);
        let lifted = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            source.act(ws, "box", &on(Verb::Start)),
        )
        .await
        .expect("a lifted hold acts at once, not after the gate's longest wait");
        assert_eq!(lifted.unwrap(), json!({ "state": "running" }));
    }

    /// As a node's agent does it: an entry the place did not find is dropped and named, and the
    /// rest of the map stays in force.
    #[tokio::test]
    async fn an_entry_the_place_did_not_find_is_dropped_and_the_rest_of_the_map_is_kept() {
        use ever_one_discovery_api::{Action, Alias, AliasMap, Verb};
        use serde_json::Value;

        let fake = Fake::default();
        let source = FixtureSource::new(fake.clone(), &json!({ "places": [] })).unwrap();
        let ws = WorkspaceId::new();
        fake.script(ws, "box", "Box", vec![Step::Fixture("small-server")]);
        source
            .scan(ws, "box", &ScanRequest::default())
            .await
            .unwrap();
        let map = AliasMap::new(vec![
            Alias {
                resource: "adp_gone".into(),
                kind: "unit".into(),
                native: "nowhere.service".into(),
            },
            Alias {
                resource: "adp_stack".into(),
                kind: "stack".into(),
                native: "shop".into(),
            },
        ])
        .unwrap();
        let synced = source
            .sync_aliases(ws, "box", &map, "adp_stack", None)
            .await
            .unwrap();
        let why = synced.refused("adp_gone").unwrap();
        assert!(why.contains("unit:nowhere.service"), "{why}");
        assert_eq!(synced.refused("adp_stack"), None);
        let on = |resource: &str, item: &str| {
            Action::new(item, Verb::Status, Value::Null)
                .with_resource(resource)
                .with_plan("adp_stack")
        };
        // The entry it found is in force; the dropped one is not adopted here.
        assert!(
            source
                .act(ws, "box", &on("adp_stack", "stack:shop"))
                .await
                .is_ok()
        );
        assert_eq!(
            source
                .act(ws, "box", &on("adp_gone", "unit:nowhere.service"))
                .await,
            Err(SourceError::Refused("this object was not adopted".into()))
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "one scenario, read top to bottom")]
    async fn a_place_acts_only_on_its_alias_map_and_the_next_scan_reports_what_changed() {
        use ever_one_discovery_api::{Action, Alias, AliasMap, State, Verb};
        use serde_json::Value;

        use super::Seen;

        let fake = Fake::default();
        let source = FixtureSource::new(fake.clone(), &json!({ "places": [] })).unwrap();
        let ws = WorkspaceId::new();
        fake.script(ws, "box", "Box", vec![Step::Fixture("small-server")]);
        let req = ScanRequest::default();
        let first = source.scan(ws, "box", &req).await.unwrap();
        let state_of = |inv: &ever_one_discovery_api::Inventory, key: &str| {
            inv.items.iter().find(|i| i.key == key).unwrap().state
        };
        assert_eq!(state_of(&first, "stack:shop"), State::Running);
        let map = AliasMap::new(vec![Alias {
            resource: "adp_stack".into(),
            kind: "stack".into(),
            native: "shop".into(),
        }])
        .unwrap();
        let synced = source
            .sync_aliases(ws, "box", &map, "adp_stack", None)
            .await
            .unwrap();
        assert!(synced.refused.is_empty(), "{synced:?}");
        assert_eq!(
            synced.offer, None,
            "a fixture place's verbs are the source's own"
        );
        let on = |verb: Verb, resource: &str, item: &str| {
            Action::new(item, verb, Value::Null)
                .with_resource(resource)
                .with_principal("acc_1")
                .with_plan("adp_stack")
        };
        let status = source
            .act(ws, "box", &on(Verb::Status, "adp_stack", "stack:shop"))
            .await
            .unwrap();
        assert_eq!(status, json!({ "state": "running" }));
        let stopped = source
            .act(ws, "box", &on(Verb::Stop, "adp_stack", "stack:shop"))
            .await
            .unwrap();
        assert_eq!(stopped, json!({ "state": "stopped" }));
        let logs = source
            .act(ws, "box", &on(Verb::Logs, "adp_stack", "stack:shop"))
            .await
            .unwrap();
        assert_eq!(logs["lines"][0], "shop is stopped");
        // An object that is not in the map is refused, whatever the item.
        assert_eq!(
            source
                .act(
                    ws,
                    "box",
                    &on(Verb::Stop, "adp_other", "unit:nginx.service")
                )
                .await,
            Err(SourceError::Refused("this object was not adopted".into()))
        );
        // The next scan reports the stack stopped, its containers with it; the rest unchanged.
        let second = source.scan(ws, "box", &req).await.unwrap();
        assert_eq!(state_of(&second, "stack:shop"), State::Stopped);
        assert_eq!(state_of(&second, "container:shop-app-1"), State::Stopped);
        assert_eq!(
            state_of(&second, "unit:nginx.service"),
            State::Running,
            "control"
        );
        assert!(second.clone().validate().is_ok());
        // A place gone offline refuses maps and verbs.
        fake.refuse_acts(ws, "box", Some(SourceError::Offline("down".into())));
        assert!(matches!(
            source
                .act(ws, "box", &on(Verb::Start, "adp_stack", "stack:shop"))
                .await,
            Err(SourceError::Offline(_))
        ));
        fake.refuse_acts(ws, "box", None);
        assert!(
            source
                .act(ws, "box", &on(Verb::Start, "adp_stack", "stack:shop"))
                .await
                .is_ok()
        );
        // Another workspace has no such place.
        assert_eq!(
            source
                .act(
                    WorkspaceId::new(),
                    "box",
                    &on(Verb::Status, "adp_stack", "stack:shop")
                )
                .await,
            Err(SourceError::NotFound)
        );
        let seen = fake.seen(ws, "box");
        assert!(matches!(&seen[0], Seen::Aliases { plan, .. } if plan == "adp_stack"));
        let verbs: Vec<Verb> = seen
            .iter()
            .filter_map(|s| match s {
                Seen::Act(a) => Some(a.verb),
                Seen::Aliases { .. } => None,
            })
            .collect();
        assert_eq!(
            verbs,
            vec![
                Verb::Status,
                Verb::Stop,
                Verb::Logs,
                Verb::Stop,
                Verb::Start,
                Verb::Start
            ]
        );
        assert_eq!(fake.aliases(ws, "box"), Some(map));
    }

    #[tokio::test]
    async fn configured_places_are_every_workspaces_and_bad_fixtures_fail_the_boot() {
        let fake = Fake::default();
        let source = FixtureSource::new(fake, &json!({})).unwrap();
        let ws = WorkspaceId::new();
        let listed = source.list(ws).await.unwrap();
        assert_eq!(listed[0].id, "demo-server", "the default demo place");
        let inventory = source
            .scan(ws, "demo-server", &ScanRequest::default())
            .await
            .unwrap();
        assert_ne!(inventory.items, Vec::<ever_one_discovery_api::Item>::new());
        assert!(
            FixtureSource::new(
                Fake::default(),
                &json!({ "places": [{ "id": "a", "name": "A", "fixture": "nope" }] })
            )
            .is_err()
        );
        assert!(super::settings(&json!({ "enabled": true, "surprise": 1 })).is_err());
    }
}
