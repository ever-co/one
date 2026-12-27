//! What a scan found: the [`Inventory`] and its [`Item`]s.
//!
//! An inventory is **facts about configuration, never measurements and never secrets**: an item
//! says what exists, how it is set up and what it is connected to. CPU use, uptime and log lines
//! travel on other paths; the value of an environment variable never travels at all (see
//! [`crate::redact`]). That rule is what makes the [`Item::fingerprint`] meaningful: it changes
//! when the thing changed, not when time passed.
//!
//! An inventory arrives from a machine the platform does not control, so the platform treats it
//! as input: [`Inventory::validate`] bounds every size and shape before anything is stored.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The inventory format's version. A reader accepts its own version and older ones.
pub const SCHEMA: u32 = 1;

/// The most items one inventory carries; a scan that found more says so in
/// [`Inventory::truncated`].
pub const MAX_ITEMS: usize = 5_000;

/// The longest item key.
pub const MAX_KEY: usize = 300;

/// The longest item name.
pub const MAX_NAME: usize = 200;

/// The most links one item carries.
pub const MAX_LINKS: usize = 64;

/// The largest serialized `attrs` of one item, in bytes.
pub const MAX_ATTRS_BYTES: usize = 32 * 1024;

/// Whether the thing runs.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// It runs.
    Running,
    /// It exists and does not run.
    Stopped,
    /// It tried to run and failed (a crashed unit, a restarting container).
    Failed,
    /// The probe could not tell, or the kind has no such notion (a certificate, a volume).
    #[default]
    Unknown,
}

impl State {
    /// The name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    /// The state named `text`; [`State::Unknown`] for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        match text {
            "running" => Self::Running,
            "stopped" => Self::Stopped,
            "failed" => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// How one item relates to another.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Link {
    /// The relation (see [`rel`]).
    pub rel: String,
    /// The other item's key.
    pub to: String,
}

/// The relations probes and refiners use. The set is open: a plugin may add its own.
pub mod rel {
    /// A container is part of a stack; a workload is part of a release.
    pub const PART_OF: &str = "part_of";
    /// A listening socket is owned by the container, unit or process that holds it.
    pub const OWNED_BY: &str = "owned_by";
    /// A site sends its traffic to a listener, a container or a unit.
    pub const ROUTES_TO: &str = "routes_to";
    /// A site is served with a certificate.
    pub const SECURED_BY: &str = "secured_by";
    /// A container mounts a volume.
    pub const MOUNTS: &str = "mounts";
    /// A container joins a network.
    pub const JOINS: &str = "joins";
    /// A schedule starts a unit.
    pub const STARTS: &str = "starts";
    /// A unit, container or process is served by a proxy that an item describes.
    pub const SERVED_BY: &str = "served_by";
}

/// What an item is for, as far as the scan can tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    /// The class (see [`class`]).
    pub class: String,
    /// The product, in lower case, when it is recognised (`postgres`, `nginx`, `redis`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    /// Its version, when the scan could read one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// How sure the classifier is, 0 to 100.
    #[serde(default)]
    pub confidence: u8,
}

/// The role classes. The set is open.
pub mod class {
    /// An application: the thing a person deployed to do their own work.
    pub const APP: &str = "app";
    /// A database server.
    pub const DATABASE: &str = "database";
    /// A cache or key-value store.
    pub const CACHE: &str = "cache";
    /// A message queue or broker.
    pub const QUEUE: &str = "queue";
    /// A reverse proxy or load balancer.
    pub const PROXY: &str = "proxy";
    /// A web server that serves files.
    pub const WEB: &str = "web";
    /// A mail server.
    pub const MAIL: &str = "mail";
    /// Monitoring, metrics or logging.
    pub const MONITORING: &str = "monitoring";
    /// Object or file storage.
    pub const STORAGE: &str = "storage";
    /// A VPN or tunnel.
    pub const TUNNEL: &str = "tunnel";
    /// A search engine.
    pub const SEARCH: &str = "search";
    /// Part of the operating system or of the platform's own tooling.
    pub const SYSTEM: &str = "system";
}

/// How much a [`Note`] matters.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Good to know.
    #[default]
    Info,
    /// Worth acting on: it will hurt one day (no restart policy, a certificate close to expiry).
    Warning,
    /// Acting on it should not wait (a database open to the internet without a firewall).
    Critical,
}

/// Something a person should know about an item. A note is a **code** plus the values that fill
/// its sentence; the words live with the surface that shows it, so they can be translated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// What it is about: a kind id's shape (`restart.none`, `port.public`, `certificate.expiring`).
    pub code: String,
    /// How much it matters.
    #[serde(default)]
    pub level: Level,
    /// The values of the note's sentence (a port, a date). Never a secret value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, Value>,
}

impl Note {
    /// A note `code` at `level`.
    #[must_use]
    pub fn new(code: &str, level: Level) -> Self {
        Self {
            code: code.to_owned(),
            level,
            data: BTreeMap::new(),
        }
    }

    /// The same note with the value `name = value`.
    #[must_use]
    pub fn with(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.data.insert(name.to_owned(), value.into());
        self
    }
}

/// The most notes one item carries.
pub const MAX_NOTES: usize = 16;

/// One thing a scan found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    /// The stable identity at this place: `<kind>:<native name>`. The same thing has the same
    /// key in every scan, which is what lets two scans be compared and an adoption survive a
    /// rescan.
    pub key: String,
    /// The item kind's id ([`crate::kinds`]).
    pub kind: String,
    /// The name a person recognises.
    pub name: String,
    /// Whether it runs.
    #[serde(default)]
    pub state: State,
    /// The probe that found it. An item a refiner made (a stack, a label-declared site, a
    /// database) names the probe its inputs came from (`engine` for a stack): the platform ages
    /// an item by its probe's report, and a refiner has no report of its own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub probe: String,
    /// The refiner that made it, when one did (`stacks`, `routes.labels`, `databases`). Like
    /// `probe`, not a fact about the item: not part of the fingerprint.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refined_by: String,
    /// The kind's own facts. Configuration only: no measurements, no secret values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attrs: BTreeMap<String, Value>,
    /// How it relates to other items of the same inventory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// It carries Ever One's own ownership labels: One created it, there is nothing to adopt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed: bool,
    /// What it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    /// What a person should know about it (see [`Note`]). Derived from the facts above, so not
    /// part of the fingerprint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<Note>,
    /// A hash of the facts above (not `probe` or `refined_by`, not `notes`): equal fingerprints mean nothing
    /// changed. [`Inventory::assemble`] sets it; a probe leaves it empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
}

impl Item {
    /// An item of `kind` whose native name at the place is `native` (a container's name, a
    /// unit's name, `tcp/0.0.0.0:443`), shown as `name`.
    #[must_use]
    pub fn new(kind: &str, native: &str, name: impl Into<String>) -> Self {
        Self {
            key: key_of(kind, native),
            kind: kind.to_owned(),
            name: name.into(),
            state: State::Unknown,
            probe: String::new(),
            refined_by: String::new(),
            attrs: BTreeMap::new(),
            links: Vec::new(),
            managed: false,
            role: None,
            notes: Vec::new(),
            fingerprint: String::new(),
        }
    }

    /// The same item in `state`.
    #[must_use]
    pub const fn in_state(mut self, state: State) -> Self {
        self.state = state;
        self
    }

    /// The same item with the fact `name = value`. A `null` value is left out.
    #[must_use]
    pub fn attr(mut self, name: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        if !value.is_null() {
            self.attrs.insert(name.to_owned(), value);
        }
        self
    }

    /// The same item linked to the item whose key is `to`.
    #[must_use]
    pub fn link(mut self, rel: &str, to: impl Into<String>) -> Self {
        self.add_link(rel, to);
        self
    }

    /// Links this item to the item whose key is `to`; a link it already has is not added twice.
    pub fn add_link(&mut self, rel: &str, to: impl Into<String>) {
        let link = Link {
            rel: rel.to_owned(),
            to: to.into(),
        };
        if !self.links.contains(&link) && self.links.len() < MAX_LINKS {
            self.links.push(link);
        }
    }

    /// Adds `note`; a code the item already carries is not added twice.
    pub fn note(&mut self, note: Note) {
        if self.notes.len() < MAX_NOTES && !self.notes.iter().any(|have| have.code == note.code) {
            self.notes.push(note);
        }
    }

    /// The fact `name` as text.
    #[must_use]
    pub fn text(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).and_then(Value::as_str)
    }

    /// The keys this item links to through `rel`.
    pub fn linked<'a>(&'a self, rel: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.links
            .iter()
            .filter(move |link| link.rel == rel)
            .map(|link| link.to.as_str())
    }

    /// The hash of this item's facts (see [`Item::fingerprint`]).
    #[must_use]
    pub fn compute_fingerprint(&self) -> String {
        let mut hash = Fnv::new();
        hash.text(&self.key);
        hash.text(&self.kind);
        hash.text(&self.name);
        hash.text(self.state.as_str());
        hash.text(if self.managed { "managed" } else { "" });
        for (name, value) in &self.attrs {
            hash.text(name);
            canonical(value, &mut hash);
        }
        let mut links: Vec<&Link> = self.links.iter().collect();
        links.sort();
        for link in links {
            hash.text(&link.rel);
            hash.text(&link.to);
        }
        if let Some(role) = &self.role {
            hash.text(&role.class);
            hash.text(role.product.as_deref().unwrap_or(""));
            hash.text(role.version.as_deref().unwrap_or(""));
        }
        hash.hex()
    }
}

/// The key of the item of `kind` whose native name is `native`.
#[must_use]
pub fn key_of(kind: &str, native: &str) -> String {
    let mut key = String::with_capacity(kind.len() + 1 + native.len());
    key.push_str(kind);
    key.push(':');
    // A key is printable ASCII without spaces, so it survives URLs, logs and command lines.
    for c in native.chars() {
        if c.is_ascii_graphic() {
            key.push(c);
        } else {
            key.push('_');
        }
    }
    if key.len() > MAX_KEY {
        // Keep the head (readable) and make the tail unique.
        let mut hash = Fnv::new();
        hash.text(native);
        key.truncate(MAX_KEY - 17);
        key.push('~');
        key.push_str(&hash.hex());
    }
    key
}

/// How one probe's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    /// It ran and reported what it found (possibly nothing).
    Ok,
    /// What it reads does not exist at this place (no container engine, no proxy).
    Skipped,
    /// It failed, or what it reads is at this place and did not answer (an engine that is
    /// restarting); the note says how. Other probes' items are still valid.
    Failed,
    /// It did not finish inside the scan's budget.
    TimedOut,
}

/// What one probe did during a scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeReport {
    /// The probe's id.
    pub id: String,
    /// The probe's version: a higher one may find more of the same things.
    #[serde(default)]
    pub version: u32,
    /// How it ended.
    pub status: ProbeStatus,
    /// How many items it reported.
    #[serde(default)]
    pub items: u32,
    /// How long it took.
    #[serde(default)]
    pub took_ms: u64,
    /// Why it was skipped or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Why an inventory is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InventoryError {
    /// A newer format than this reader knows.
    #[error("inventory schema {0} is newer than this reader ({SCHEMA})")]
    Schema(u32),
    /// More items than [`MAX_ITEMS`].
    #[error("an inventory carries at most {MAX_ITEMS} items, this one has {0}")]
    TooManyItems(usize),
    /// An item is malformed.
    #[error("item `{key}`: {reason}")]
    Item {
        /// The item's key (shortened).
        key: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// A probe report is malformed.
    #[error("probe report `{id}`: {reason}")]
    Report {
        /// The report's id (shortened, printable).
        id: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// An answer marked [`Inventory::unchanged`] carries items: it is either, never both.
    #[error("an \"unchanged\" answer carries no items, this one has {0}")]
    UnchangedWithItems(usize),
}

/// The most probe reports one inventory carries.
pub const MAX_REPORTS: usize = 256;

/// The longest probe id (an item's `probe` and `refined_by`, a report's `id`).
pub const MAX_PROBE_ID: usize = 64;

/// The longest role class, product or version, in characters.
pub const MAX_ROLE_TEXT: usize = 100;

/// The longest probe report note, in characters; a longer one is cut.
pub const MAX_REPORT_NOTE: usize = 500;

/// The largest serialized `data` of one note, in bytes.
pub const MAX_NOTE_DATA_BYTES: usize = 2 * 1024;

/// Whether `c` is one of Unicode's bidirectional embedding, override or isolate controls
/// (U+202A–U+202E, U+2066–U+2069). They are format characters, not control ones, and they reverse
/// or reorder the text that follows them wherever it is shown (a name in "Release `<name>`?"),
/// so no text from outside keeps them.
#[must_use]
pub const fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Whether `c` is dropped from text from outside: a control character but a tab and a line feed,
/// or a bidirectional control.
const fn dropped(c: char) -> bool {
    (c.is_control() && c != '\t' && c != '\n') || is_bidi_control(c)
}

/// Text from outside without control characters: NUL (which Postgres refuses in `text` and
/// `jsonb`) and every other control character is dropped, except a tab and a line feed, which a
/// configuration fact may hold; and without the bidirectional controls ([`is_bidi_control`]).
#[must_use]
pub fn clean_text(text: &str) -> String {
    text.chars().filter(|c| !dropped(*c)).collect()
}

/// Whether `text` holds no control character at all (an object key, a short identifier).
fn printable(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

/// Cleans every string of `value` in place ([`clean_text`]). An object key with a control
/// character is refused (`false`): a fact's name is never cleaned into another name.
fn clean_value(value: &mut Value) -> bool {
    match value {
        Value::String(s) => {
            if s.chars().any(dropped) {
                *s = clean_text(s);
            }
            true
        }
        Value::Array(items) => items.iter_mut().all(clean_value),
        Value::Object(map) => {
            map.keys().all(|key| printable(key)) && map.values_mut().all(clean_value)
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
    }
}

/// Checks and cleans one item's role, links, probe ids, notes and attributes.
fn clean_item(item: &mut Item) -> Result<(), &'static str> {
    for id in [&item.probe, &item.refined_by] {
        if !id.is_empty() && (id.len() > MAX_PROBE_ID || !crate::kinds::valid_kind(id)) {
            return Err("a probe id is not a kind id of at most 64 characters");
        }
    }
    for link in &item.links {
        if !crate::kinds::valid_kind(&link.rel)
            || link.to.is_empty()
            || link.to.len() > MAX_KEY
            || !link.to.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("a link is not a relation id and a key");
        }
    }
    if let Some(role) = &mut item.role {
        for text in [
            Some(&mut role.class),
            role.product.as_mut(),
            role.version.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            *text = clean_text(text);
            if text.chars().count() > MAX_ROLE_TEXT {
                return Err("a role's class, product or version is longer than 100 characters");
            }
        }
    }
    for note in &mut item.notes {
        if !note.data.keys().all(|key| printable(key)) || !note.data.values_mut().all(clean_value) {
            return Err("a note's data has a name with a control character");
        }
        let size = serde_json::to_vec(&note.data).map_or(usize::MAX, |bytes| bytes.len());
        if size > MAX_NOTE_DATA_BYTES {
            return Err("a note's data is larger than 2 KiB");
        }
    }
    if !item.attrs.keys().all(|key| printable(key)) || !item.attrs.values_mut().all(clean_value) {
        return Err("an attribute's name has a control character");
    }
    Ok(())
}

/// The answer of a scan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Inventory {
    /// The format's version ([`SCHEMA`]).
    pub schema: u32,
    /// When the scan started, in milliseconds since the Unix epoch, by the scanner's clock.
    #[serde(default)]
    pub scanned_at_ms: u64,
    /// How long the whole scan took.
    #[serde(default)]
    pub took_ms: u64,
    /// What each probe did.
    #[serde(default)]
    pub probes: Vec<ProbeReport>,
    /// What was found, sorted by key.
    #[serde(default)]
    pub items: Vec<Item>,
    /// More was found than the inventory carries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// What the place carries out in place on an adopted thing now (a server's agent says it on
    /// every scan: the verbs its owner allows, of what it can do). `None` when the place does not
    /// say; a source whose verbs are its places' then offers nothing until it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_place: Option<crate::adopt::InPlaceOffer>,
    /// The place found what the asker said it holds (the request's
    /// [`known`](crate::probe::ScanRequest::known) is this scan's [`Inventory::digest`]), so the
    /// items are left out (spec 080 decision 13). The rest (when, the probes, the offer) is this
    /// scan's own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
}

impl Inventory {
    /// An inventory of `items` as `probes` reported them: one item per key (the first report of a
    /// key wins and takes the later reports' links), links to keys that are not in the inventory
    /// dropped, items sorted by key, fingerprints set, and at most [`MAX_ITEMS`] items kept.
    #[must_use]
    pub fn assemble(
        scanned_at_ms: u64,
        took_ms: u64,
        probes: Vec<ProbeReport>,
        items: Vec<Item>,
    ) -> Self {
        let mut by_key: BTreeMap<String, Item> = BTreeMap::new();
        for item in items {
            match by_key.get_mut(&item.key) {
                Some(first) => {
                    for link in item.links {
                        first.add_link(&link.rel, link.to);
                    }
                    if first.role.is_none() {
                        first.role = item.role;
                    }
                }
                None => {
                    by_key.insert(item.key.clone(), item);
                }
            }
        }
        let truncated = by_key.len() > MAX_ITEMS;
        let mut items: Vec<Item> = by_key.into_values().take(MAX_ITEMS).collect();
        let keys: BTreeSet<String> = items.iter().map(|item| item.key.clone()).collect();
        for item in &mut items {
            item.links.retain(|link| keys.contains(&link.to));
            item.fingerprint = item.compute_fingerprint();
        }
        Self {
            schema: SCHEMA,
            scanned_at_ms,
            took_ms,
            probes,
            items,
            truncated,
            in_place: None,
            unchanged: false,
        }
    }

    /// The digest of what this scan found: each item's key, fingerprint, probe and notes, in key
    /// order (spec 080 decision 13), as 64 hexadecimal digits of SHA-256. Two scans with the same
    /// digest found the same things with the same facts and notes, so an asker that stored one
    /// learns nothing new from the other's items. The decision names the fingerprints; the notes
    /// and the probe count too because the platform keeps them beside the fingerprint (a
    /// certificate's `certificate.expiring` comes with time, its facts do not change).
    ///
    /// SHA-256, not the fingerprints' 64-bit hash: one value stands for the whole place, and a
    /// 64-bit one can be matched on purpose by whoever controls one free-form fact there (a
    /// container label) and knows the rest, which would hide a new or removed item. A collision of
    /// one item's fingerprint hides at most a change of that item's facts, as it did before there
    /// was a digest.
    #[must_use]
    pub fn digest(&self) -> String {
        let mut items: Vec<&Item> = self.items.iter().collect();
        items.sort_by(|a, b| a.key.cmp(&b.key));
        let mut hash = Sha(<sha2::Sha256 as sha2::Digest>::new());
        hash.bytes(&(items.len() as u64).to_le_bytes());
        for item in items {
            hash.text(&item.key);
            hash.text(&item.compute_fingerprint());
            hash.text(&item.probe);
            hash.bytes(&(item.notes.len() as u64).to_le_bytes());
            for note in &item.notes {
                canonical(
                    &serde_json::to_value(note).unwrap_or(Value::Null),
                    &mut hash,
                );
            }
        }
        hex::encode(sha2::Digest::finalize(hash.0))
    }

    /// This scan's answer to an asker that holds `known`: the header alone, marked
    /// [`Inventory::unchanged`], when `known` is the [`Inventory::digest`] of this scan as the
    /// asker stores it; else the whole inventory.
    ///
    /// As the asker stores it: validated ([`Inventory::validate`]), so its text cleaned. The digest
    /// of the scan as found would differ for a place with a control character in any fact, and that
    /// place would never be answered "unchanged". A scan the asker would refuse is answered whole,
    /// and refused there.
    #[must_use]
    pub fn answering(mut self, known: Option<&str>) -> Self {
        let Some(known) = known else {
            return self;
        };
        let stored = self.clone().validate().map(|stored| stored.digest());
        if stored.is_ok_and(|stored| stored == known) {
            self.items.clear();
            self.unchanged = true;
        }
        self
    }

    /// Whether every probe ran to its end (`ok` or `skipped`): a scan with a failed or timed-out
    /// probe may lack what is there.
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.probes
            .iter()
            .all(|report| matches!(report.status, ProbeStatus::Ok | ProbeStatus::Skipped))
    }

    /// Checks the bounds and shapes of an inventory that came from outside, cleans its text, and
    /// sets every fingerprint from the item's own facts (a sender's fingerprint is never
    /// trusted).
    ///
    /// Cleaning: every string value of `attrs`, of a note's `data`, of a role and a report's note
    /// loses its control characters but a tab and a line feed ([`clean_text`]; NUL never reaches
    /// storage, which refuses it). Names are never cleaned into other names: a key, an object
    /// key, an item name, a link, a probe id with a control character is refused.
    ///
    /// # Errors
    /// [`InventoryError`] names the first thing that is out of bounds.
    pub fn validate(mut self) -> Result<Self, InventoryError> {
        if self.schema > SCHEMA {
            return Err(InventoryError::Schema(self.schema));
        }
        if self.items.len() > MAX_ITEMS {
            return Err(InventoryError::TooManyItems(self.items.len()));
        }
        if self.unchanged && !self.items.is_empty() {
            return Err(InventoryError::UnchangedWithItems(self.items.len()));
        }
        if self.probes.len() > MAX_REPORTS {
            return Err(InventoryError::Report {
                id: String::new(),
                reason: "an inventory carries at most 256 probe reports",
            });
        }
        for report in &mut self.probes {
            if report.id.len() > MAX_PROBE_ID || !crate::kinds::valid_kind(&report.id) {
                return Err(InventoryError::Report {
                    id: clean_text(&report.id).chars().take(64).collect(),
                    reason: "the id is not a kind id of at most 64 characters",
                });
            }
            if let Some(note) = &mut report.note {
                *note = clean_text(note).chars().take(MAX_REPORT_NOTE).collect();
            }
        }
        let mut seen = BTreeSet::new();
        for item in &mut self.items {
            // A name is what a person reads, not an identity (the key, ASCII only, is): it loses
            // the bidirectional controls, and what is left must still be a name.
            if item.name.chars().any(is_bidi_control) {
                item.name = item.name.chars().filter(|c| !is_bidi_control(*c)).collect();
            }
            let refuse = |reason| InventoryError::Item {
                key: item.key.chars().take(80).collect(),
                reason,
            };
            if item.key.is_empty()
                || item.key.len() > MAX_KEY
                || !item.key.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(refuse("the key is not 1 to 300 printable ASCII characters"));
            }
            if !crate::kinds::valid_kind(&item.kind) {
                return Err(refuse("the kind is not a kind id"));
            }
            if !item.key.starts_with(item.kind.as_str())
                || item.key.as_bytes().get(item.kind.len()) != Some(&b':')
            {
                return Err(refuse("the key does not start with the kind"));
            }
            if item.name.is_empty()
                || item.name.chars().count() > MAX_NAME
                || item.name.chars().any(char::is_control)
            {
                return Err(refuse("the name is not 1 to 200 printable characters"));
            }
            if item.links.len() > MAX_LINKS {
                return Err(refuse("too many links"));
            }
            if item.notes.len() > MAX_NOTES
                || item
                    .notes
                    .iter()
                    .any(|note| !crate::kinds::valid_kind(&note.code))
            {
                return Err(refuse("the notes are not at most 16 well-formed codes"));
            }
            let attrs = serde_json::to_vec(&item.attrs).map_or(usize::MAX, |bytes| bytes.len());
            if attrs > MAX_ATTRS_BYTES {
                return Err(refuse("the attributes are larger than 32 KiB"));
            }
            if !seen.insert(item.key.clone()) {
                return Err(refuse("the key appears twice"));
            }
            if let Err(reason) = clean_item(item) {
                return Err(InventoryError::Item {
                    key: item.key.chars().take(80).collect(),
                    reason,
                });
            }
            item.fingerprint = item.compute_fingerprint();
        }
        self.items.sort_by(|a, b| a.key.cmp(&b.key));
        // What the place offers: what does not fit is left out, never refused.
        self.in_place = self.in_place.map(crate::adopt::InPlaceOffer::bounded);
        Ok(self)
    }

    /// The item whose key is `key`.
    #[must_use]
    pub fn item(&self, key: &str) -> Option<&Item> {
        self.items
            .binary_search_by(|item| item.key.as_str().cmp(key))
            .ok()
            .and_then(|at| self.items.get(at))
    }

    /// The items of `kind`.
    pub fn of_kind<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Item> + 'a {
        self.items.iter().filter(move |item| item.kind == kind)
    }
}

/// What a hash is fed: bytes, and texts that carry their length.
trait Hashing {
    fn bytes(&mut self, bytes: &[u8]);

    /// A length-prefixed text, so `("ab", "c")` and `("a", "bc")` differ.
    fn text(&mut self, text: &str) {
        self.bytes(&(text.len() as u64).to_le_bytes());
        self.bytes(text.as_bytes());
    }
}

/// FNV-1a, 64 bits: an item's fingerprint, a change detector for one item, not a security
/// boundary.
struct Fnv(u64);

impl Fnv {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

impl Hashing for Fnv {
    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// SHA-256: the digest of a whole scan ([`Inventory::digest`]).
struct Sha(sha2::Sha256);

impl Hashing for Sha {
    fn bytes(&mut self, bytes: &[u8]) {
        sha2::Digest::update(&mut self.0, bytes);
    }
}

/// Feeds `value` to the hash in one canonical form: object keys in order, whatever order the
/// map type in use keeps.
fn canonical(value: &Value, hash: &mut impl Hashing) {
    match value {
        Value::Null => hash.bytes(b"n"),
        Value::Bool(b) => hash.bytes(if *b { b"t" } else { b"f" }),
        Value::Number(n) => {
            hash.bytes(b"#");
            hash.text(&n.to_string());
        }
        Value::String(s) => {
            hash.bytes(b"s");
            hash.text(s);
        }
        Value::Array(items) => {
            hash.bytes(b"[");
            for item in items {
                canonical(item, hash);
            }
            hash.bytes(b"]");
        }
        Value::Object(map) => {
            hash.bytes(b"{");
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                hash.text(key);
                if let Some(inner) = map.get(key) {
                    canonical(inner, hash);
                }
            }
            hash.bytes(b"}");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Inventory, InventoryError, Item, MAX_KEY, ProbeReport, ProbeStatus, State, rel};

    /// Makes one item invalid in one way.
    type Spoil = fn(&mut Item);

    fn report(id: &str, items: u32) -> ProbeReport {
        ProbeReport {
            id: id.into(),
            version: 1,
            status: ProbeStatus::Ok,
            items,
            took_ms: 3,
            note: None,
        }
    }

    #[test]
    fn a_key_is_the_kind_and_the_native_name_and_stays_printable() {
        assert_eq!(
            Item::new("container", "shop-web-1", "shop-web-1").key,
            "container:shop-web-1"
        );
        assert_eq!(
            Item::new("unit", "my app.service", "x").key,
            "unit:my_app.service"
        );
        let long = "x".repeat(1_000);
        let a = Item::new("site", &long, "x").key;
        let b = Item::new("site", &format!("{long}y"), "x").key;
        assert_eq!(a.len(), MAX_KEY);
        assert_ne!(a, b, "two long names keep two keys");
    }

    #[test]
    fn the_fingerprint_follows_the_facts_and_nothing_else() {
        let item = || {
            Item::new("container", "web", "web")
                .in_state(State::Running)
                .attr("image", "nginx:1.27")
                .attr("ports", json!([{"host": 80, "container": 8080}]))
        };
        let base = item().compute_fingerprint();
        assert_eq!(
            base,
            item().compute_fingerprint(),
            "the same facts hash the same"
        );
        let mut probed = item();
        probed.probe = "engine".into();
        assert_eq!(
            base,
            probed.compute_fingerprint(),
            "who found it is not a fact about it"
        );
        assert_ne!(base, item().in_state(State::Stopped).compute_fingerprint());
        assert_ne!(
            base,
            item().attr("image", "nginx:1.28").compute_fingerprint()
        );
        assert_ne!(
            base,
            item()
                .link(rel::PART_OF, "stack:shop")
                .compute_fingerprint()
        );
        // Key order inside a nested object does not matter.
        let one = Item::new("c", "x", "x").attr("o", json!({"a": 1, "b": 2}));
        let two = Item::new("c", "x", "x").attr("o", json!({"b": 2, "a": 1}));
        assert_eq!(one.compute_fingerprint(), two.compute_fingerprint());
    }

    #[test]
    fn assemble_merges_reports_of_one_key_and_drops_dangling_links() {
        let inventory = Inventory::assemble(
            1,
            2,
            vec![report("engine", 2), report("stacks", 1)],
            vec![
                Item::new("container", "web", "web").link(rel::PART_OF, "stack:shop"),
                Item::new("stack", "shop", "shop"),
                Item::new("container", "web", "ignored")
                    .link(rel::MOUNTS, "volume:gone")
                    .link(rel::JOINS, "stack:shop"),
            ],
        );
        assert_eq!(inventory.items.len(), 2);
        let web = inventory.item("container:web").unwrap();
        assert_eq!(web.name, "web", "the first report of a key wins");
        let links: Vec<_> = web
            .links
            .iter()
            .map(|l| (l.rel.as_str(), l.to.as_str()))
            .collect();
        assert_eq!(
            links,
            vec![("part_of", "stack:shop"), ("joins", "stack:shop")]
        );
        assert!(!web.fingerprint.is_empty());
        assert!(inventory.item("volume:gone").is_none());
    }

    #[test]
    fn validate_refuses_what_is_out_of_bounds_and_recomputes_fingerprints() {
        let good = || Inventory::assemble(1, 2, vec![], vec![Item::new("unit", "a.service", "a")]);
        let mut forged = good();
        forged.items[0].fingerprint = "forged".into();
        let checked = forged.validate().unwrap();
        assert_eq!(checked.items[0].fingerprint, good().items[0].fingerprint);

        let mut newer = good();
        newer.schema = 99;
        assert_eq!(newer.validate(), Err(InventoryError::Schema(99)));

        let cases: [(&str, Spoil); 5] = [
            ("key", |i| i.key = "unit:a b".into()),
            ("kind", |i| i.kind = "Unit".into()),
            ("prefix", |i| i.key = "other:a.service".into()),
            ("name", |i| i.name = "a\nb".into()),
            ("attrs", |i| {
                i.attrs.insert("big".into(), "x".repeat(40_000).into());
            }),
        ];
        for (what, spoil) in cases {
            let mut inventory = good();
            spoil(&mut inventory.items[0]);
            assert!(
                matches!(inventory.validate(), Err(InventoryError::Item { .. })),
                "{what} is refused"
            );
        }
        let mut twice = good();
        twice.items.push(twice.items[0].clone());
        assert!(matches!(twice.validate(), Err(InventoryError::Item { .. })));
    }

    #[test]
    fn validate_cleans_control_characters_from_values_and_refuses_them_in_names() {
        let with_nul = || {
            let mut item = Item::new("unit", "a.service", "a")
                .attr("exec", "/bin/a\u{0}--x\u{1b}[31m\tb\nc")
                .attr("env", json!([{ "name": "A", "note": "x\u{0}y" }]));
            item.role = Some(super::Role {
                class: "app\u{0}".into(),
                product: Some("shop\u{7}".into()),
                version: None,
                confidence: 1,
            });
            item.notes
                .push(super::Note::new("port.public", super::Level::Info).with("port", "8\u{0}0"));
            let mut report = report("units", 1);
            report.note = Some(format!("why\u{0}{}", "x".repeat(600)));
            Inventory::assemble(1, 1, vec![report], vec![item])
        };
        let clean = with_nul().validate().unwrap();
        let text = serde_json::to_string(&clean).unwrap();
        assert!(!text.contains("\\u0000"), "no NUL is left: {text}");
        assert!(!text.contains("\\u001b") && !text.contains("\\u0007"));
        let item = &clean.items[0];
        assert_eq!(
            item.text("exec"),
            Some("/bin/a--x[31m\tb\nc"),
            "tab and line feed stay"
        );
        assert_eq!(item.attrs["env"][0]["note"], "xy");
        assert_eq!(item.role.as_ref().unwrap().class, "app");
        assert_eq!(item.notes[0].data["port"], "80");
        let note = clean.probes[0].note.as_ref().unwrap();
        assert!(note.starts_with("whyx") && note.chars().count() == super::MAX_REPORT_NOTE);
        // The fingerprint is the cleaned facts' (a resend with the same NULs compares equal).
        assert_eq!(item.fingerprint, item.compute_fingerprint());
        // Control: clean text passes unchanged.
        let plain = Inventory::assemble(
            1,
            1,
            vec![],
            vec![Item::new("unit", "b.service", "b").attr("exec", "/bin/b --x")],
        );
        assert_eq!(plain.clone().validate().unwrap(), plain);

        // Names are never cleaned into other names: refused.
        let refused: [(&str, Spoil); 7] = [
            ("attr name", |i| {
                i.attrs.insert("ex\u{0}ec".into(), json!(1));
            }),
            ("nested name", |i| {
                i.attrs.insert("env".into(), json!({ "A\u{0}": 1 }));
            }),
            ("note data name", |i| {
                i.notes
                    .push(super::Note::new("a.b", super::Level::Info).with("p\u{0}", 1));
            }),
            ("note data size", |i| {
                i.notes
                    .push(super::Note::new("a.b", super::Level::Info).with("p", "x".repeat(3_000)));
            }),
            ("link", |i| {
                i.links.push(super::Link {
                    rel: "Owned By".into(),
                    to: "unit:x".into(),
                });
            }),
            ("probe", |i| i.probe = "Engine\u{0}".into()),
            ("role", |i| {
                i.role = Some(super::Role {
                    class: "x".repeat(101),
                    product: None,
                    version: None,
                    confidence: 0,
                });
            }),
        ];
        for (what, spoil) in refused {
            let mut inventory = plain.clone();
            spoil(&mut inventory.items[0]);
            assert!(
                matches!(inventory.validate(), Err(InventoryError::Item { .. })),
                "{what} is refused"
            );
        }
        let mut bad_report = plain.clone();
        bad_report.probes.push(report("Not An Id", 0));
        assert!(matches!(
            bad_report.validate(),
            Err(InventoryError::Report { .. })
        ));
        let mut many = plain;
        many.probes = (0..=super::MAX_REPORTS)
            .map(|n| report(&format!("p{n}"), 0))
            .collect();
        assert!(matches!(
            many.validate(),
            Err(InventoryError::Report { .. })
        ));
    }

    #[test]
    fn validate_drops_the_bidirectional_controls_from_names_roles_facts_and_notes() {
        // U+202E (right-to-left override) and U+2066 (left-to-right isolate) reverse or reorder
        // what follows them wherever the text is shown.
        let spoiled = || {
            let mut item = Item::new("unit", "evil.service", "evil\u{202E}gnp.exe")
                .attr("exec", "/bin/a \u{2066}--flag\u{2069}")
                .attr("labels", json!({ "owner": "ops\u{202B}team" }));
            item.role = Some(super::Role {
                class: "app".into(),
                product: Some("sh\u{202D}op".into()),
                version: Some("1\u{202A}.2".into()),
                confidence: 50,
            });
            item.notes.push(
                super::Note::new("port.public", super::Level::Info).with("port", "8\u{202C}0"),
            );
            let mut report = report("units", 1);
            report.note = Some("why\u{2067}not".into());
            Inventory::assemble(1, 1, vec![report], vec![item])
        };
        let clean = spoiled().validate().unwrap();
        let text = serde_json::to_string(&clean).unwrap();
        for c in ['\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}'] {
            assert!(!text.contains(c), "{c:?} is left in {text}");
        }
        for c in ['\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}'] {
            assert!(!text.contains(c), "{c:?} is left in {text}");
        }
        let item = &clean.items[0];
        assert_eq!(
            item.name, "evilgnp.exe",
            "the name keeps every other character"
        );
        assert_eq!(item.text("exec"), Some("/bin/a --flag"));
        assert_eq!(item.attrs["labels"]["owner"], "opsteam");
        let role = item.role.as_ref().unwrap();
        assert_eq!(
            (role.product.as_deref(), role.version.as_deref()),
            (Some("shop"), Some("1.2"))
        );
        assert_eq!(item.notes[0].data["port"], "80");
        assert_eq!(clean.probes[0].note.as_deref(), Some("whynot"));
        assert_eq!(item.fingerprint, item.compute_fingerprint());
        // Control: other format characters and other scripts stay (a zero-width joiner, Arabic).
        let kept = Inventory::assemble(
            1,
            1,
            vec![],
            vec![Item::new("unit", "b.service", "متجر\u{200D}b").attr("exec", "/bin/متجر")],
        );
        assert_eq!(kept.clone().validate().unwrap(), kept);
        // A name made only of those controls is no name.
        let empty = Inventory::assemble(
            1,
            1,
            vec![],
            vec![Item::new("unit", "c.service", "\u{202E}\u{2066}")],
        );
        assert!(matches!(empty.validate(), Err(InventoryError::Item { .. })));
        assert!(super::is_bidi_control('\u{202E}') && !super::is_bidi_control('\u{200D}'));
    }

    #[test]
    fn an_inventory_reads_back_from_json_and_older_senders_may_omit_fields() {
        let inventory = Inventory::assemble(
            10,
            20,
            vec![report("engine", 1)],
            vec![Item::new("container", "web", "web").in_state(State::Running)],
        );
        let text = serde_json::to_string(&inventory).unwrap();
        assert_eq!(serde_json::from_str::<Inventory>(&text).unwrap(), inventory);
        let sparse: Inventory = serde_json::from_value(json!({
            "schema": 1,
            "items": [{"key": "unit:x.service", "kind": "unit", "name": "x"}]
        }))
        .unwrap();
        assert_eq!(sparse.items[0].state, State::Unknown);
        assert!(sparse.validate().is_ok());
    }
}

#[cfg(test)]
mod digest_tests {
    use serde_json::json;

    use super::{Inventory, Item, Level, Note, ProbeReport, ProbeStatus, State};

    fn items() -> Vec<Item> {
        let mut web = Item::new("container", "web", "web")
            .in_state(State::Running)
            .attr("image", "nginx:1.27");
        web.probe = "engine".into();
        let mut cert = Item::new("certificate", "shop", "shop").attr("not_after", "2027-01-01");
        cert.probe = "certificates".into();
        vec![web, cert]
    }

    fn scan(at: u64, items: Vec<Item>) -> Inventory {
        let report = ProbeReport {
            id: "engine".into(),
            version: 1,
            status: ProbeStatus::Ok,
            items: 1,
            took_ms: at,
            note: None,
        };
        Inventory::assemble(at, at, vec![report], items)
    }

    /// Spec 080 decision 13: the digest follows what a scan found (each item's fingerprint, probe
    /// and notes), not when or how long it ran, nor the order the probes reported in.
    #[test]
    fn the_digest_follows_what_was_found_and_nothing_else() {
        let base = scan(1, items()).digest();
        let mut reversed = items();
        reversed.reverse();
        assert_eq!(
            base,
            scan(2, reversed).digest(),
            "another time, another order"
        );

        let mut fact = items();
        fact[0] = fact[0].clone().attr("image", "nginx:1.28");
        let mut noted = items();
        noted[1].note(Note::new("certificate.expiring", Level::Warning));
        let mut probed = items();
        probed[0].probe = "compose".into();
        let mut fewer = items();
        fewer.pop();
        for (what, changed) in [
            ("a fact", fact),
            ("a note", noted),
            ("the probe", probed),
            ("an item fewer", fewer),
        ] {
            assert_ne!(base, scan(1, changed).digest(), "{what}");
        }
        // The platform's copy (validated, fingerprints set again) has the agent's digest.
        let sent = scan(1, items());
        let stored: Inventory = serde_json::from_value(json!(sent)).unwrap();
        assert_eq!(stored.validate().unwrap().digest(), base);
    }

    /// One value stands for a whole place, so it is 256 bits of SHA-256, not the fingerprints' 64
    /// bits, which can be matched on purpose.
    #[test]
    fn the_digest_is_256_bits_wide() {
        let digest = scan(1, items()).digest();
        assert_eq!(digest.len(), 64, "{digest}");
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{digest}"
        );
        // Not a wider spelling of a 64-bit value.
        assert_ne!(&digest[..48], "0".repeat(48), "{digest}");
        // An item's own fingerprint stays as it was (stored fingerprints keep comparing).
        assert_eq!(items()[0].compute_fingerprint().len(), 16);
    }

    /// The asker stores the scan validated, its text cleaned; a place with a control character in a
    /// fact still gets "unchanged" when nothing changed.
    #[test]
    fn an_asker_that_stored_the_cleaned_scan_gets_unchanged() {
        let mut dirty = items();
        dirty[0] = dirty[0]
            .clone()
            .attr("command", "nginx -g \u{1b}[0mdaemon off;");
        let found = scan(1, dirty);
        let stored = found.clone().validate().unwrap();
        assert_ne!(
            stored.digest(),
            found.digest(),
            "cleaning changed what is hashed"
        );
        let answer = found.clone().answering(Some(&stored.digest()));
        assert!(answer.unchanged && answer.items.is_empty(), "{answer:?}");
        // Control: a scan the asker would refuse is answered whole.
        let mut refused = found;
        refused.items[0].key = "container:\u{7}".into();
        let held = stored.digest();
        assert!(!refused.answering(Some(&held)).unchanged);
    }

    #[test]
    fn an_asker_that_holds_the_digest_gets_the_header_alone() {
        let inventory = scan(5, items());
        let held = inventory.digest();
        let same = inventory.clone().answering(Some(&held));
        assert!(same.unchanged && same.items.is_empty());
        assert_eq!((same.scanned_at_ms, same.probes.len()), (5, 1));
        assert_eq!(
            inventory.clone().answering(Some("0000000000000000")),
            inventory
        );
        assert_eq!(inventory.clone().answering(None), inventory);
        // On the wire, a full answer does not carry the mark at all.
        assert!(json!(inventory).get("unchanged").is_none());
        assert_eq!(json!(same)["unchanged"], true);
    }

    /// An answer is "unchanged" or carries items, never both: a reader that took the items of
    /// such an answer would store a scan the place says it did not send.
    #[test]
    fn an_unchanged_answer_with_items_is_refused() {
        let mut both = scan(5, items());
        both.unchanged = true;
        assert_eq!(
            both.validate(),
            Err(super::InventoryError::UnchangedWithItems(2))
        );
        // Control: the header alone passes, and so do the items alone.
        let held = scan(5, items()).digest();
        let header = scan(5, items()).answering(Some(&held));
        assert!(
            header
                .validate()
                .is_ok_and(|v| v.unchanged && v.items.is_empty())
        );
        assert!(scan(5, items()).validate().is_ok());
    }
}
