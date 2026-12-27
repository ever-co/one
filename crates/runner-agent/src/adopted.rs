//! The `adopted.*` commands (spec 080 / H59 decisions 23 to 26): operating an adopted thing in
//! place.
//!
//! A person adopted a container, a Compose stack or a service; nothing at the place changed.
//! The platform may now ask this node for the thing's status or log, or to start, stop, restart
//! or reload it where it is. This module is the agent's side, and the second exception to the
//! rule that the agent acts only on objects it created (spec 026 decision 4, under spec 025
//! decision 14): **the agent acts only on objects the platform named in its alias map**, and
//! refuses every other object before anything runs.
//!
//! # Only what this node's Ever One signed (spec 025 decision 14)
//!
//! Every command is signed by the Ever One this node enrolled with, over its plan id and its
//! payload; the runtime checks the signature against the key the node pinned and tells the
//! handlers what it was verified under ([`crate::link::signed_under`]). The handlers never check
//! a signature themselves.
//!
//! - **Nothing pinned, nothing in place.** While the node has pinned no key (it has no
//!   certificate yet), it takes no alias map and acts on no adopted object: the answer to a map
//!   says it holds no entry and offers nothing (`unsigned`), every scan says the same, and a verb
//!   is refused `forbidden`. The platform then says the server's agent has no certificate yet.
//! - **A map is in force only under the key it came with.** The map is kept with what its command
//!   was verified under. A map kept before (an older agent's file, or one sent before the node
//!   pinned a key) or verified under another key or for another node (the node enrolled again,
//!   or the key changed) is not in force: every verb on it is refused until Ever One sends the map
//!   again, which it does before each act.
//!
//! # The host's owner decides ([`Mode`], `ONE_AGENT_ADOPTED`)
//!
//! Nothing here is on unless the host's owner turns it on:
//!
//! | `ONE_AGENT_ADOPTED` | Commands the agent has |
//! |---|---|
//! | `off` (the default) | none: the platform is told `unsupported` |
//! | `read` | `adopted.aliases`, `adopted.status`, `adopted.logs` |
//! | `control` | also `adopted.start`, `.stop`, `.restart`, `.reload` |
//!
//! | Command | Payload | Answer |
//! |---|---|---|
//! | `adopted.aliases` | `{ "aliases": [ { "resource", "kind", "native" } ] }` (the whole map) | `{ "aliases": n, "refused": [ { "resource", "why" } ], "allows": "<mode>", "verbs": { "<kind>": [ "<verb>", … ] }, "unlogged"?: true }` |
//! | `adopted.status` | `{ "resource": "…" }` | `{ "state", "since"?, "detail"?, "members"? }` |
//! | `adopted.logs` | `{ "resource": "…", "args": { "lines": n }? }` | `{ "lines": [ … ], "truncated": bool }` |
//! | `adopted.start`, `.stop`, `.restart`, `.reload` | `{ "resource": "…" }` | `{ "state", "members"? }` read back after the act |
//!
//! - **A map names only what this node found.** Every alias must be the key of an item of this
//!   node's own inventory, of a kind that can be adopted, pass the predicate the platform's plan
//!   applies too ([`admission::refusal`]: not managed by Ever One, not a part of the system, not a
//!   service the host cannot do without), and be admitted by its provider (never the agent's own
//!   container). **An alias that fails is dropped and named in the answer, with why** (`refused`);
//!   the rest of the map is saved and in force. A map that is not a valid map at all is refused
//!   whole, and the old one stays.
//! - **What a map is checked against**: the last scan, while it is at most [`SCAN_MAX_AGE`] old and
//!   the probes that find the kinds the map names all ran to their end in it
//!   ([`InPlace::probes`](ever_one_discovery_api::InPlace::probes)): `ok`, or `skipped` because
//!   what they read is not at this place (no engine socket). A probe that failed or ran out of time
//!   (an engine whose socket is there but that does not answer reports `failed`) matters only for
//!   what it would have found: a map naming only services is checked against the last scan when the
//!   engine probe did not finish in it. A scan in which the probe for a kind the map names did not
//!   finish is reused for at most [`RESCAN_AFTER`]; once that probe has not finished
//!   [`BACK_OFF_AFTER`] scans in a row, each such scan is reused twice as long as the one before,
//!   up to [`SCAN_MAX_AGE`], so a probe that hangs does not make a map wait for it every 30
//!   seconds; the first scan in which it finishes starts over (`backed_off`). An alias whose object
//!   the last scan did not find is checked again against one new scan before it is dropped (an
//!   object made since), unless that scan already looked for it: it was made for a map naming the
//!   alias, the probes for its kind finished, and it is less than [`LOOK_AGAIN_AFTER`] old. So an
//!   alias this node never finds makes at most one scan per [`LOOK_AGAIN_AFTER`], and an object
//!   removed and made again under its name while a scan ran is found within it. A map makes at most
//!   one new scan per [`RESCAN_AFTER`] (per the backed-off interval while a probe for a kind it
//!   names keeps not finishing).
//! - **What the node offers** ([`InPlaceOffer`]: what the host's owner allows, of what its
//!   providers can do) is in the answer to every map (`allows`, `verbs`) and, through
//!   [`advertising`], on every scan, so the platform offers and asks for nothing else (P5). In
//!   `control` without a usable state directory it offers reading only and says why (`unlogged`),
//!   so the platform names `ONE_AGENT_STATE` next to the verbs it does not offer.
//! - A resource that is not in the map is refused `forbidden` and no provider is called. A kind
//!   no provider acts on, or a verb its provider does not list, is `unsupported`.
//! - Replacing the map and every verb that changes something carry `command.plan`, the id of the
//!   plan the person confirmed; the command's signature covers it.
//! - **No change without its log line.** A verb that changes something is done only when its
//!   `started` line was written to `<state dir>/actions.log`; the line after it says `ok` or
//!   `failed` with the duration, and a command cut off at its expiry still gets its closing line
//!   (`code=expired`). A refusal is one `refused` line. A line carries names and ids, never a
//!   payload.
//! - The map is kept in memory and, with a state directory, in `<state dir>/aliases.json`
//!   (owner-only, with what its command was verified under), from which it is loaded at start.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ever_one_adopted::files;
use ever_one_discovery_api::admission::{self, Candidate};
use ever_one_discovery_api::adopt::{ALIASES_COMMAND, IN_PLACE};
use ever_one_discovery_api::{
    ActError, ActRequest, Alias, AliasMap, InPlaceOffer, InPlaceSet, Inventory, Item, ItemKinds,
    ProbeStatus, RefusedAlias, ScanRequest, Scanner, Verb, redact,
};
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use serde_json::{Value, json};

use crate::link::{CommandHandler, Handlers};

/// The file the alias map is kept in, inside the agent's state directory.
pub const ALIASES_FILE: &str = "aliases.json";

/// The host-side log of what the agent did to adopted objects, inside its state directory.
pub const ACTIONS_LOG: &str = "actions.log";

/// The agent setting that turns this on: `off` (the default), `read` or `control`.
pub const SETTING: &str = "ONE_AGENT_ADOPTED";

/// How old a scan may be to check a new alias map against; an older one is made again.
pub const SCAN_MAX_AGE: Duration = Duration::from_mins(15);

/// The shortest time between two scans made for alias maps outside [`SCAN_MAX_AGE`]: a scan for an
/// alias the last scan did not look for, and a scan after one in which the probe for a kind the map
/// names did not finish. Thirty seconds: long enough that a probe that keeps failing does not make
/// every act at this node scan; short enough that an object made a moment ago is found on the next
/// act.
pub const RESCAN_AFTER: Duration = Duration::from_secs(30);

/// How long a scan's miss is remembered: an alias a scan looked for and did not find is looked for
/// again by one new scan once that scan is this old. Three minutes: an object removed and made
/// again under its name while a scan ran is found within them, not after [`SCAN_MAX_AGE`]; an alias
/// never found makes at most one scan per three minutes.
pub const LOOK_AGAIN_AFTER: Duration = Duration::from_mins(3);

/// From how many scans in a row in which a probe did not finish the scans made for maps that need
/// it back off: the first two such scans are reused for [`RESCAN_AFTER`], the third for twice that,
/// the fourth for four times, and so on up to [`SCAN_MAX_AGE`] (`backed_off`). A probe that hangs
/// (an engine that takes the connection and never answers) then costs a map its wait once per
/// interval, not every 30 seconds; a probe that fails once or twice (an engine restarting) is asked
/// again after 30 seconds as before.
pub const BACK_OFF_AFTER: u32 = 3;

/// The largest alias file read at start.
const MAX_ALIASES_FILE: u64 = 4 * 1024 * 1024;

/// The longest value written into an audit line, in characters.
const MAX_AUDIT_VALUE: usize = 255;

/// The most refused aliases named in one refusal.
const MAX_NAMED_REFUSALS: usize = 20;

/// What the host's owner lets Ever One do with adopted things on this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Nothing: no `adopted.*` command is handled.
    #[default]
    Off,
    /// The alias map, status and logs.
    Read,
    /// Also start, stop, restart and reload.
    Control,
}

impl Mode {
    /// The mode named `text` (`off`, `read`, `control`, in any case).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "read" => Some(Self::Read),
            "control" => Some(Self::Control),
            _ => None,
        }
    }

    /// The mode set in `env` ([`SETTING`]); [`Mode::Off`] when it is not set, and when it is set
    /// to something else (said in the log).
    #[must_use]
    pub fn from_env(env: &std::collections::BTreeMap<String, String>) -> Self {
        match env.get(SETTING).map(|value| value.trim()) {
            None | Some("") => Self::Off,
            Some(value) => Self::parse(value).unwrap_or_else(|| {
                tracing::warn!(
                    setting = SETTING,
                    "is `off`, `read` or `control`; anything else is `off`"
                );
                Self::Off
            }),
        }
    }

    /// The word for it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::Control => "control",
        }
    }

    /// The verbs it allows.
    #[must_use]
    pub const fn verbs(self) -> &'static [Verb] {
        match self {
            Self::Off => &[],
            Self::Read => &[Verb::Status, Verb::Logs],
            Self::Control => IN_PLACE,
        }
    }
}

/// How the `adopted.*` handlers are set up, read once at start.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    /// What the host's owner allows ([`SETTING`]).
    pub mode: Mode,
    /// Where the alias map and the actions log are kept.
    pub state_dir: Option<PathBuf>,
    /// The shortest time between two scans made for alias maps outside [`SCAN_MAX_AGE`]; `None`
    /// is [`RESCAN_AFTER`]. **For tests only**: no environment setting reads it, so an agent
    /// always runs with [`RESCAN_AFTER`]; an end-to-end test that waits for a rescan sets it short
    /// instead of sleeping 30 seconds.
    pub rescan_after: Option<Duration>,
}

impl Settings {
    /// The settings in the agent's environment `env`: the mode ([`SETTING`]) and, unless it is
    /// off, the state directory: the agent's own (`configured`), else `/var/lib/ever-one` when
    /// it runs on the host as the superuser (created owner-only).
    #[must_use]
    pub fn from_env(
        env: &std::collections::BTreeMap<String, String>,
        configured: Option<&Path>,
        host_root: &Path,
    ) -> Self {
        let mode = Mode::from_env(env);
        if mode == Mode::Off {
            return Self {
                mode,
                ..Self::default()
            };
        }
        let state_dir =
            ever_one_adopted::state_dir(configured, host_root).unwrap_or_else(|error| {
                tracing::warn!(%error, "no state directory for adopted things");
                None
            });
        Self {
            mode,
            state_dir,
            rescan_after: None,
        }
    }
}

/// Where an act stands, in an audit line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// It is about to be done.
    Started,
    /// It was done.
    Ok,
    /// It was tried and failed, or it was cut off.
    Failed,
    /// It was refused, and nothing was done.
    Refused,
}

impl Phase {
    /// The word in the line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Refused => "refused",
        }
    }
}

/// One line of the host-side log of what the agent did to adopted objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLine<'a> {
    /// When, in milliseconds since the Unix epoch (this host's clock).
    pub at_ms: u64,
    /// Where the act stands.
    pub phase: Phase,
    /// The verb (`restart`), or `aliases` for a replacement of the map.
    pub verb: &'a str,
    /// The platform's resource id, when there is one.
    pub resource: Option<&'a str>,
    /// The object's kind, when known.
    pub kind: Option<&'a str>,
    /// The object's own name at this place, when known.
    pub native: Option<&'a str>,
    /// Who asked (the command's principal).
    pub principal: Option<&'a str>,
    /// The plan the person confirmed (the command's plan).
    pub plan: Option<&'a str>,
    /// How many entries the new alias map has (replacements only).
    pub entries: Option<usize>,
    /// How many entries of the map sent were dropped, each named in the answer (replacements
    /// only, when any were).
    pub dropped: Option<usize>,
    /// How long the act took (lines after it).
    pub duration_ms: Option<u64>,
    /// The error code of a refusal or a failure.
    pub code: Option<&'a str>,
}

impl<'a> AuditLine<'a> {
    /// A line of `phase` for `verb` now, with nothing else known yet.
    #[must_use]
    pub fn new(phase: Phase, verb: &'a str) -> Self {
        Self {
            at_ms: now_ms(),
            phase,
            verb,
            resource: None,
            kind: None,
            native: None,
            principal: None,
            plan: None,
            entries: None,
            dropped: None,
            duration_ms: None,
            code: None,
        }
    }
}

/// The text of an audit line: the time (RFC 3339, UTC), the phase, then `key=value` fields.
/// A missing value is `-`; every value has user-info of URLs removed, is cut to 255 characters,
/// and is quoted with escapes (as a JSON string) when it holds a space, a quote, `=`, a control
/// character, a line or paragraph separator or a direction override, so one act is always one
/// line that reads as it is.
///
/// ```text
/// 2026-11-13T10:00:00.000Z ok verb=restart resource=res_1 kind=container native=shop-web principal=acc_1 plan=pln_1 duration_ms=812
/// ```
#[must_use]
pub fn audit_line(line: &AuditLine<'_>) -> String {
    use std::fmt::Write as _;

    let mut text = format!(
        "{} {} verb={} resource={} kind={} native={} principal={} plan={}",
        rfc3339(line.at_ms),
        line.phase.as_str(),
        value(Some(line.verb)),
        value(line.resource),
        value(line.kind),
        value(line.native),
        value(line.principal),
        value(line.plan),
    );
    if let Some(entries) = line.entries {
        let _ = write!(text, " entries={entries}");
    }
    if let Some(dropped) = line.dropped {
        let _ = write!(text, " dropped={dropped}");
    }
    if let Some(duration) = line.duration_ms {
        let _ = write!(text, " duration_ms={duration}");
    }
    if let Some(code) = line.code {
        let _ = write!(text, " code={}", value(Some(code)));
    }
    text
}

/// A character that changes how a line reads without being seen: a line or paragraph separator,
/// a direction mark, embedding, override or isolate.
const fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{0085}' | '\u{2028}' | '\u{2029}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// One value of an audit line.
fn value(text: Option<&str>) -> String {
    use std::fmt::Write as _;

    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return "-".to_owned();
    };
    let clean: String = redact::url(text).chars().take(MAX_AUDIT_VALUE).collect();
    if !clean.chars().any(|c| {
        c.is_whitespace() || c.is_control() || invisible(c) || matches!(c, '"' | '=' | '\\')
    }) {
        return clean;
    }
    let mut quoted = String::with_capacity(clean.len() + 2);
    quoted.push('"');
    for c in clean.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            c if c.is_control() || invisible(c) => {
                let _ = write!(quoted, "\\u{:04x}", u32::from(c));
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// `ms` milliseconds since the Unix epoch as RFC 3339 in UTC with milliseconds
/// (`2026-11-13T10:00:00.000Z`).
#[must_use]
pub fn rfc3339(ms: u64) -> String {
    let (secs, millis) = (ms / 1_000, ms % 1_000);
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// The proleptic Gregorian date `days` days after 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The plan id a command carries, when it carries one that is not blank. The command's signature
/// covers it, and the handlers act only on a command the runtime verified under the key this
/// node pinned ([`Kept::in_force`]).
fn confirmed(plan: Option<&str>) -> Option<&str> {
    plan.map(str::trim).filter(|plan| !plan.is_empty())
}

/// What a command was verified under, as the runtime says it ([`crate::link::signed_under`]).
/// A field, so the handlers' tests can say it without a runtime.
type SignedUnder = fn() -> Option<String>;

/// The alias map this node keeps, with what the command that sent it was verified under.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Kept {
    #[serde(flatten)]
    map: AliasMap,
    /// The [`crate::identity::signer_id`] the map's command was verified under: One's key this
    /// node pinned, and the node. None for a map kept before the node checked it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signed_under: Option<String>,
}

impl Kept {
    /// The map in force for a command verified under `under`: the kept map, when it was verified
    /// under the same key for the same node; nothing while nothing is pinned, for a map kept
    /// unverified, and for one verified under another key or for another node.
    fn in_force(&self, under: Option<&str>) -> Option<&AliasMap> {
        match (under, self.signed_under.as_deref()) {
            (Some(now), Some(then)) if now == then => Some(&self.map),
            _ => None,
        }
    }
}

/// What a person reads, through the platform, for a verb asked of a node that has pinned no key:
/// it cannot tell that the request comes from its Ever One.
const NOT_SIGNED: &str = "this node has no certificate from Ever One yet, so it cannot tell that \
     a request comes from it, and it acts on no adopted object";

/// What a person reads for a verb on a map kept unverified, or verified under another key or for
/// another node.
const NOT_IN_FORCE: &str = "the alias map this node keeps was not sent under the key of the \
     Ever One it answers to now, so nothing in it is in force until Ever One sends it again";

/// What the handlers share.
struct Adopted {
    set: InPlaceSet,
    /// What the host's owner allows: the verbs offered are these, of what the providers can do.
    mode: Mode,
    /// The node's own scanner: a new map is checked against what it finds.
    scanner: Arc<dyn Scanner>,
    kinds: ItemKinds,
    /// The last scan made for a map.
    scanned: tokio::sync::Mutex<Option<Arc<Scanned>>>,
    scan_max_age: Duration,
    rescan_after: Duration,
    look_again_after: Duration,
    aliases: RwLock<Arc<Kept>>,
    /// One replacement at a time, so two never interleave their writes of the file.
    replacing: tokio::sync::Mutex<()>,
    /// A checked state directory.
    state_dir: Option<PathBuf>,
    /// What the command being handled was verified under.
    signed_under: SignedUnder,
}

/// A scan made for a map: when, what it found, which probes did not run to their end (and in how
/// many scans in a row), and what the map it was made for named (it looked for those).
struct Scanned {
    at: Instant,
    inventory: Inventory,
    /// Each probe that failed or ran out of time, with in how many scans in a row it did not run
    /// to its end, this one included (the scans made for maps).
    unfinished: HashMap<String, u32>,
    /// The item keys the map it was made for named.
    sought: HashSet<String>,
}

impl Scanned {
    /// In how many scans in a row, this one included, a probe that finds things of one of `kinds`
    /// did not run to its end ([`InPlace::probes`]: every probe, for a kind whose provider names
    /// none); the longest such run, and 0 when they all finished in this scan.
    ///
    /// [`InPlace::probes`]: ever_one_discovery_api::InPlace::probes
    fn unfinished_for<'k>(
        &self,
        set: &InPlaceSet,
        kinds: impl IntoIterator<Item = &'k str>,
    ) -> u32 {
        kinds
            .into_iter()
            .map(|kind| {
                let probes = set.probes(kind);
                if probes.is_empty() {
                    self.unfinished.values().copied().max().unwrap_or(0)
                } else {
                    probes
                        .iter()
                        .filter_map(|probe| self.unfinished.get(*probe).copied())
                        .max()
                        .unwrap_or(0)
                }
            })
            .max()
            .unwrap_or(0)
    }

    /// Whether the probes that find things of each of `kinds` ran to their end.
    fn finished_for<'k>(&self, set: &InPlaceSet, kinds: impl IntoIterator<Item = &'k str>) -> bool {
        self.unfinished_for(set, kinds) == 0
    }

    /// Whether this scan already looked for the object of `alias` and did not find it, and that is
    /// still remembered: it was made for a map naming it, the probes for its kind finished, and it
    /// is less than `remembered` old.
    fn looked_for(&self, set: &InPlaceSet, alias: &Alias, remembered: Duration) -> bool {
        self.at.elapsed() < remembered
            && alias.key().is_some_and(|key| self.sought.contains(&key))
            && self.finished_for(set, [alias.kind.as_str()])
    }
}

/// Whether a probe that ended with `status` ran to its end: `ok`, or `skipped` (what it reads is
/// not at this place). Every status is named, so one added later is placed here before this builds.
const fn finished(status: ProbeStatus) -> bool {
    match status {
        ProbeStatus::Ok | ProbeStatus::Skipped => true,
        ProbeStatus::Failed | ProbeStatus::TimedOut => false,
    }
}

/// How long a scan in which a probe a map needs did not run to its end, `streak` scans in a row,
/// is reused: `base` (the rescan interval) while the streak is shorter than [`BACK_OFF_AFTER`],
/// then doubled for each scan more, never longer than `most` (the age a finished scan is kept)
/// unless `base` itself is longer.
fn backed_off(base: Duration, streak: u32, most: Duration) -> Duration {
    let doublings = streak.saturating_sub(BACK_OFF_AFTER - 1).min(16);
    base.saturating_mul(1 << doublings).min(most.max(base))
}

/// One alias of a map that may not be in it.
struct Refused {
    index: usize,
    why: String,
    /// The last scan did not find its object (a new scan may).
    unseen: bool,
}

impl Adopted {
    /// The shared state, with the alias map loaded from `state_dir` when it holds one. A state
    /// directory that is not safe to use ([`files::check_dir`]) is not used.
    fn new(
        set: InPlaceSet,
        scanner: Arc<dyn Scanner>,
        state_dir: Option<PathBuf>,
        mode: Mode,
    ) -> Self {
        let state_dir = state_dir.filter(|dir| match files::check_dir(dir) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, dir = %dir.display(), "not used as the state directory of adopted things");
                false
            }
        });
        let adopted = Self {
            set,
            mode,
            scanner,
            kinds: ItemKinds::new(),
            scanned: tokio::sync::Mutex::new(None),
            scan_max_age: SCAN_MAX_AGE,
            rescan_after: RESCAN_AFTER,
            look_again_after: LOOK_AGAIN_AFTER,
            aliases: RwLock::new(Arc::new(Kept::default())),
            replacing: tokio::sync::Mutex::new(()),
            state_dir,
            signed_under: crate::link::signed_under,
        };
        if let Some(dir) = adopted.dir() {
            let loaded = load(&dir.join(ALIASES_FILE));
            *adopted
                .aliases
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Arc::new(loaded);
        }
        adopted
    }

    /// The state directory, when it is set and exists.
    fn dir(&self) -> Option<&Path> {
        self.state_dir.as_deref().filter(|dir| dir.is_dir())
    }

    /// The alias map now, with what it was verified under.
    fn aliases(&self) -> Arc<Kept> {
        self.aliases
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Appends `line` to the actions log. `true` when it was written; `false` without a state
    /// directory or when the write failed.
    async fn audit(&self, line: &AuditLine<'_>) -> bool {
        let Some(dir) = self.dir() else {
            return false;
        };
        let path = dir.join(ACTIONS_LOG);
        let text = audit_line(line);
        match tokio::task::spawn_blocking(move || files::append_private(&path, &text)).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::warn!(%error, "the actions log could not be written");
                false
            }
            Err(_) => false,
        }
    }

    /// The shortest time between `last` and a new scan made for a map naming `kinds` because a
    /// probe for one of them did not run to its end in `last`: `rescan_after`, backed off while
    /// that probe keeps not finishing ([`backed_off`]).
    fn rescan_interval<'k>(
        &self,
        last: &Scanned,
        kinds: impl IntoIterator<Item = &'k str>,
    ) -> Duration {
        backed_off(
            self.rescan_after,
            last.unfinished_for(&self.set, kinds),
            self.scan_max_age,
        )
    }

    /// What this node found, for `map`: the last scan when it is at most `scan_max_age` old and
    /// the probes for the kinds `map` names ran to their end in it; a scan in which one of them
    /// did not is reused only until `rescan_after` has passed, longer while that probe keeps not
    /// finishing ([`Adopted::rescan_interval`]), so a probe that keeps failing does not make every
    /// map scan; else a new one.
    async fn inventory(&self, map: &AliasMap) -> Arc<Scanned> {
        let mut scanned = self.scanned.lock().await;
        if let Some(last) = scanned.as_ref() {
            let kinds = || map.aliases.iter().map(|alias| alias.kind.as_str());
            let keep = if last.finished_for(&self.set, kinds()) {
                self.scan_max_age
            } else {
                self.rescan_interval(last, kinds())
            };
            if last.at.elapsed() < keep {
                return last.clone();
            }
        }
        self.scan(&mut scanned, map).await
    }

    /// A newer scan than `used`, for `map`, which names something `used` did not find: the last
    /// scan when another map made it since `used`; else a new one, unless the last one was made
    /// less than `rescan_after` ago, or longer while a probe for a kind `map` names keeps not
    /// finishing (`None`: then `used` stands).
    async fn rescan(&self, used: &Scanned, map: &AliasMap) -> Option<Arc<Scanned>> {
        let mut scanned = self.scanned.lock().await;
        if let Some(last) = scanned.as_ref() {
            if last.at > used.at {
                return Some(last.clone());
            }
            let kinds = map.aliases.iter().map(|alias| alias.kind.as_str());
            if last.at.elapsed() < self.rescan_interval(last, kinds) {
                return None;
            }
        }
        Some(self.scan(&mut scanned, map).await)
    }

    /// Scans now for `map`, and keeps the scan as the last one. A probe that did not run to its
    /// end counts one more scan in a row than in the last scan; one that did starts over.
    async fn scan(&self, scanned: &mut Option<Arc<Scanned>>, map: &AliasMap) -> Arc<Scanned> {
        let inventory = self.scanner.scan(&ScanRequest::default()).await;
        let before = scanned.as_ref().map(|last| &last.unfinished);
        let unfinished = inventory
            .probes
            .iter()
            .filter(|report| !finished(report.status))
            .map(|report| {
                let streak = before
                    .and_then(|before| before.get(&report.id))
                    .copied()
                    .unwrap_or(0);
                (report.id.clone(), streak.saturating_add(1))
            })
            .collect();
        let fresh = Arc::new(Scanned {
            at: Instant::now(),
            inventory,
            unfinished,
            sought: map.aliases.iter().filter_map(Alias::key).collect(),
        });
        *scanned = Some(fresh.clone());
        fresh
    }

    /// Each alias of `map` that may not be in it, given what this node found, and why.
    fn refusals(&self, map: &AliasMap, found: &Scanned) -> Vec<Refused> {
        let items: HashMap<&str, &Item> = found
            .inventory
            .items
            .iter()
            .map(|item| (item.key.as_str(), item))
            .collect();
        // How long after `found` a map like this one makes a new scan, and whether that wait grows:
        // only while a probe the map's kinds need did not finish.
        let kinds = || map.aliases.iter().map(|alias| alias.kind.as_str());
        let wait = || self.rescan_interval(found, kinds());
        let backs_off = || !found.finished_for(&self.set, kinds());
        let mut refused = Vec::new();
        for (index, alias) in map.aliases.iter().enumerate() {
            let (why, unseen) = match alias.key() {
                None => (
                    Some("its name cannot be matched to one found item".to_owned()),
                    false,
                ),
                Some(key) => match items.get(key.as_str()) {
                    None => (
                        Some(unseen_why(
                            &found.inventory,
                            wait(),
                            backs_off().then_some(self.scan_max_age),
                        )),
                        true,
                    ),
                    Some(item) => (self.why_not(alias, item), false),
                },
            };
            if let Some(why) = why {
                refused.push(Refused { index, why, unseen });
            }
        }
        refused
    }

    /// Each alias of `map` this node will not act on, and why: checked against what it found, and
    /// against one newer scan when the map names something not found that the scan did not
    /// already look for in the last `look_again_after` (made since), at most one new scan per
    /// `rescan_after`.
    async fn checked(&self, map: &AliasMap) -> Vec<Refused> {
        let found = self.inventory(map).await;
        let refused = self.refusals(map, &found);
        let not_looked_for = |refused: &Refused| {
            refused.unseen
                && map
                    .aliases
                    .get(refused.index)
                    .is_some_and(|alias| !found.looked_for(&self.set, alias, self.look_again_after))
        };
        if refused.iter().any(not_looked_for)
            && let Some(newer) = self.rescan(&found, map).await
        {
            return self.refusals(map, &newer);
        }
        refused
    }

    /// Why `alias` may not name the found `item`, if it may not.
    fn why_not(&self, alias: &Alias, item: &Item) -> Option<String> {
        if !self
            .kinds
            .get(&alias.kind)
            .is_some_and(|kind| kind.adoptable)
        {
            return Some("its kind cannot be adopted".to_owned());
        }
        // The one predicate the platform's plan applies too.
        if let Some(refusal) = admission::refusal(&Candidate::of(item)) {
            return Some(refusal.why().to_owned());
        }
        self.set
            .provider(&alias.kind)
            .and_then(|provider| provider.admit(alias, item).err())
    }

    /// `adopted.aliases`: replaces the whole map with the entries of `command` this node may act
    /// on; each other entry is dropped and named in the answer, with why.
    async fn replace(&self, command: &Command) -> Outcome {
        let started = Instant::now();
        let plan = confirmed(command.plan.as_deref());
        let mut line = AuditLine::new(Phase::Refused, "aliases");
        line.principal = command.principal.as_deref();
        line.plan = plan;
        let Some(under) = (self.signed_under)() else {
            // Nothing pinned: the map is not taken, and the answer says why nothing is offered,
            // so the platform asks for no verb and says so (spec 025 decision 14).
            line.code = Some(ErrorCode::FORBIDDEN);
            self.audit(&line).await;
            return Outcome::Ok {
                value: self.answer(0, &[]),
            };
        };
        if plan.is_none() {
            return self
                .refuse(
                    true,
                    &mut line,
                    ErrorCode::FORBIDDEN,
                    "replacing the alias map needs the id of the plan the person confirmed".into(),
                )
                .await;
        }
        let map = match serde_json::from_value::<AliasMap>(command.payload.clone()) {
            Ok(map) => map,
            Err(e) => {
                return self
                    .refuse(
                        true,
                        &mut line,
                        ErrorCode::INVALID,
                        format!("not an alias map: {e}"),
                    )
                    .await;
            }
        };
        line.entries = Some(map.len());
        if let Err(e) = map.validate() {
            return self
                .refuse(true, &mut line, ErrorCode::INVALID, e.to_string())
                .await;
        }
        let (kept, dropped) = split(&map, &self.checked(&map).await);
        if !dropped.is_empty() {
            tracing::info!(
                dropped = dropped.len(),
                "adopted things: entries of the alias map this node will not act on were dropped: {}",
                naming(&dropped)
            );
        }
        let _one_at_a_time = self.replacing.lock().await;
        line.entries = Some(kept.len());
        line.dropped = (!dropped.is_empty()).then_some(dropped.len());
        line.phase = Phase::Started;
        if !self.audit(&line).await && self.dir().is_some() {
            return Outcome::error(
                ErrorCode::FAILED,
                "the actions log could not be written; the map is unchanged",
            );
        }
        let kept = Kept {
            map: kept,
            signed_under: Some(under),
        };
        if let Some(dir) = self.dir()
            && let Err(error) = save(&dir.join(ALIASES_FILE), &kept).await
        {
            line.at_ms = now_ms();
            line.phase = Phase::Failed;
            line.code = Some(ErrorCode::FAILED);
            line.duration_ms = Some(elapsed_ms(started));
            self.audit(&line).await;
            return Outcome::error(
                ErrorCode::FAILED,
                format!("the alias map could not be saved: {error}"),
            );
        }
        let entries = kept.map.len();
        *self.aliases.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(kept);
        line.at_ms = now_ms();
        line.phase = Phase::Ok;
        line.duration_ms = Some(elapsed_ms(started));
        self.audit(&line).await;
        Outcome::Ok {
            value: self.answer(entries, &dropped),
        }
    }

    /// The answer to `adopted.aliases`: how many entries this node keeps, the ones it dropped
    /// (each with why), and what it carries out in place now, with why it offers less
    /// (`unlogged`, `unsigned`) when it does.
    fn answer(&self, entries: usize, dropped: &[RefusedAlias]) -> Value {
        let offer = self.offer();
        let mut value = json!({
            "aliases": entries,
            "refused": dropped,
            "allows": offer.allows,
            "verbs": offer.verbs,
        });
        if offer.unlogged {
            value["unlogged"] = Value::Bool(true);
        }
        if offer.unsigned {
            value["unsigned"] = Value::Bool(true);
        }
        value
    }

    /// What this node carries out in place: what the host's owner allows, of what its providers
    /// can do, and nothing while it has pinned no key.
    fn offer(&self) -> InPlaceOffer {
        offer(
            &self.set,
            self.mode,
            self.dir().is_some(),
            (self.signed_under)().is_some(),
        )
    }

    /// `adopted.<verb>`: the verb on the adopted object the payload names, before `deadline`.
    async fn act(&self, verb: Verb, command: &Command, deadline: Option<Instant>) -> Outcome {
        let started = Instant::now();
        let changing = !verb.read_only();
        let plan = confirmed(command.plan.as_deref());
        let mut line = AuditLine::new(Phase::Refused, verb.as_str());
        line.principal = command.principal.as_deref();
        line.plan = plan;
        let request = match serde_json::from_value::<ActRequest>(command.payload.clone()) {
            Ok(request) => request,
            Err(e) => {
                return self
                    .refuse(
                        changing,
                        &mut line,
                        ErrorCode::INVALID,
                        format!("not a request for an adopted object: {e}"),
                    )
                    .await;
            }
        };
        line.resource = Some(&request.resource);
        let under = (self.signed_under)();
        let kept = self.aliases();
        let Some(map) = kept.in_force(under.as_deref()) else {
            let why = if under.is_none() {
                NOT_SIGNED
            } else {
                NOT_IN_FORCE
            };
            return self
                .refuse(changing, &mut line, ErrorCode::FORBIDDEN, why.to_owned())
                .await;
        };
        let Some(alias) = map.lookup(&request.resource) else {
            return self
                .refuse(
                    changing,
                    &mut line,
                    ErrorCode::FORBIDDEN,
                    "this object was not adopted".to_owned(),
                )
                .await;
        };
        line.kind = Some(&alias.kind);
        line.native = Some(&alias.native);
        if changing && plan.is_none() {
            let why = format!(
                "`{}` changes what runs and needs the id of the plan the person confirmed",
                verb.as_str()
            );
            return self
                .refuse(changing, &mut line, ErrorCode::FORBIDDEN, why)
                .await;
        }
        let Some(provider) = self.set.provider(&alias.kind) else {
            let why = format!("nothing at this place acts on a {}", alias.kind);
            return self
                .refuse(changing, &mut line, ErrorCode::UNSUPPORTED, why)
                .await;
        };
        if !provider.verbs(&alias.kind).contains(&verb) {
            let why = provider.unsupported(&alias.kind, verb);
            return self
                .refuse(changing, &mut line, ErrorCode::UNSUPPORTED, why)
                .await;
        }
        let mut unfinished = None;
        if changing {
            match self.begin(&mut line, started, deadline).await {
                Ok(open) => unfinished = Some(open),
                Err((code, why)) => return Outcome::error(code, why),
            }
        }
        let outcome = outcome(provider.act(alias, verb, &request.args, deadline).await);
        if let Some(mut unfinished) = unfinished {
            closing(&mut line, &outcome, started);
            self.audit(&line).await;
            unfinished.finished();
        }
        outcome
    }

    /// Writes the `started` line of a change: without it the change is not made. The value it
    /// answers writes the closing line if the act is cut off.
    async fn begin(
        &self,
        line: &mut AuditLine<'_>,
        started: Instant,
        deadline: Option<Instant>,
    ) -> Result<Unfinished, (&'static str, &'static str)> {
        let Some(dir) = self.dir() else {
            return Err((
                ErrorCode::FORBIDDEN,
                "a change needs its line in the actions log, and this agent has no usable \
                 state directory; nothing was done",
            ));
        };
        line.phase = Phase::Started;
        if !self.audit(line).await {
            return Err((
                ErrorCode::FAILED,
                "the actions log could not be written; nothing was done",
            ));
        }
        Ok(Unfinished::of(
            line,
            dir.join(ACTIONS_LOG),
            started,
            deadline,
        ))
    }

    /// Refuses a command; the refusal of a change is logged.
    async fn refuse(
        &self,
        changing: bool,
        line: &mut AuditLine<'_>,
        code: &'static str,
        why: String,
    ) -> Outcome {
        if changing {
            line.phase = Phase::Refused;
            line.code = Some(code);
            self.audit(line).await;
        }
        Outcome::error(code, why)
    }
}

/// The closing line of a change that was started and never answered: the runtime drops the
/// handler at the command's expiry (or the agent stops), and this writes `failed` with
/// `code=expired` (or `code=interrupted`) as it goes.
struct Unfinished {
    path: PathBuf,
    verb: String,
    resource: Option<String>,
    kind: Option<String>,
    native: Option<String>,
    principal: Option<String>,
    plan: Option<String>,
    started: Instant,
    deadline: Option<Instant>,
    open: bool,
}

impl Unfinished {
    fn of(
        line: &AuditLine<'_>,
        path: PathBuf,
        started: Instant,
        deadline: Option<Instant>,
    ) -> Self {
        let own = |text: Option<&str>| text.map(str::to_owned);
        Self {
            path,
            verb: line.verb.to_owned(),
            resource: own(line.resource),
            kind: own(line.kind),
            native: own(line.native),
            principal: own(line.principal),
            plan: own(line.plan),
            started,
            deadline,
            open: true,
        }
    }

    /// The act was answered: its own line closes it.
    fn finished(&mut self) {
        self.open = false;
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let expired = self.deadline.is_some_and(|at| Instant::now() >= at);
        let line = AuditLine {
            at_ms: now_ms(),
            phase: Phase::Failed,
            verb: &self.verb,
            resource: self.resource.as_deref(),
            kind: self.kind.as_deref(),
            native: self.native.as_deref(),
            principal: self.principal.as_deref(),
            plan: self.plan.as_deref(),
            entries: None,
            dropped: None,
            duration_ms: Some(elapsed_ms(self.started)),
            code: Some(if expired { "expired" } else { "interrupted" }),
        };
        if let Err(error) = files::append_private(&self.path, &audit_line(&line)) {
            tracing::warn!(%error, "the actions log could not be written");
        }
    }
}

/// `line` as the closing line of a change that ended with `outcome`.
fn closing<'a>(line: &mut AuditLine<'a>, outcome: &'a Outcome, started: Instant) {
    line.at_ms = now_ms();
    line.duration_ms = Some(elapsed_ms(started));
    if let Outcome::Error { code, .. } = outcome {
        line.phase = if matches!(
            code.as_str(),
            ErrorCode::FORBIDDEN | ErrorCode::INVALID | ErrorCode::UNSUPPORTED
        ) {
            Phase::Refused
        } else {
            Phase::Failed
        };
        line.code = Some(code.as_str());
    } else {
        line.phase = Phase::Ok;
    }
}

/// The dropped entries for the agent's log: the first ones by resource and why, then how many
/// more.
fn naming(dropped: &[RefusedAlias]) -> String {
    let mut text = dropped
        .iter()
        .take(MAX_NAMED_REFUSALS)
        .map(|refused| format!("{}: {}", refused.resource, refused.why))
        .collect::<Vec<_>>()
        .join("; ");
    if dropped.len() > MAX_NAMED_REFUSALS {
        let more = dropped.len() - MAX_NAMED_REFUSALS;
        text.push_str("; and ");
        text.push_str(&more.to_string());
        text.push_str(" more");
    }
    text
}

/// Why an alias whose object `found` does not hold is dropped: the node did not find it, and, when
/// a probe of that scan did not run to its end, which ones (it may be there all the same) and how
/// soon a new scan looks for it: `wait` after that scan (the rescan interval as backed off for the
/// probe's streak), each scan after it waiting longer while the probe keeps not finishing, up to
/// `latest` ([`backed_off`]). A map handed over before then is checked against the same scan, so it
/// is not "the next map". `latest` is `None` when the wait does not grow: the probes that did not
/// finish are none the map's kinds need.
fn unseen_why(found: &Inventory, wait: Duration, latest: Option<Duration>) -> String {
    let unfinished: Vec<&str> = found
        .probes
        .iter()
        .filter(|report| !finished(report.status))
        .map(|report| report.id.as_str())
        .collect();
    if unfinished.is_empty() {
        return "this node did not find it".to_owned();
    }
    let longer = match latest {
        Some(latest) if wait < latest => format!(
            "; while the probe keeps not finishing, each scan waits longer, up to {}",
            spoken(latest)
        ),
        _ => String::new(),
    };
    format!(
        "this node did not find it (its last scan's {} probe did not finish; a new scan looks for it {} after that one at the soonest{longer})",
        unfinished.join(", "),
        spoken(wait),
    )
}

/// `duration` in whole minutes when it is one, else in seconds, rounded up.
fn spoken(duration: Duration) -> String {
    let seconds = duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0));
    if seconds >= 60 && seconds % 60 == 0 {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

/// `map` split into the entries this node takes and the ones it drops (`refused`), each named by
/// its resource with why.
fn split(map: &AliasMap, refused: &[Refused]) -> (AliasMap, Vec<RefusedAlias>) {
    let dropped = refused
        .iter()
        .filter_map(|r| {
            map.aliases.get(r.index).map(|alias| RefusedAlias {
                resource: alias.resource.clone(),
                why: r.why.clone(),
            })
        })
        .collect();
    let kept = AliasMap {
        aliases: map
            .aliases
            .iter()
            .enumerate()
            .filter(|(index, _)| !refused.iter().any(|r| r.index == *index))
            .map(|(_, alias)| alias.clone())
            .collect(),
    };
    (kept, dropped)
}

/// What the providers of `set` carry out in place under `mode`: what the host's owner allows, of
/// what they can do. Without a usable state directory (`logged` false) nothing that changes what
/// runs is offered, since no change is made without its line in the actions log; `allows` still
/// says `control`, and `unlogged` says why the rest is not offered, so the platform names the state
/// directory. While the node has pinned no key of its Ever One (`signed` false) nothing is offered,
/// and `unsigned` says why (spec 025 decision 14).
#[must_use]
pub fn offer(set: &InPlaceSet, mode: Mode, logged: bool, signed: bool) -> InPlaceOffer {
    let unlogged = mode == Mode::Control && !logged;
    let unsigned = mode != Mode::Off && !signed;
    let verbs = if unsigned {
        &[]
    } else if unlogged {
        Mode::Read.verbs()
    } else {
        mode.verbs()
    };
    InPlaceOffer {
        unlogged,
        unsigned,
        ..InPlaceOffer::of(set, mode.as_str(), verbs)
    }
}

/// `scanner`, with what this node carries out in place ([`offer`] of `set` as `settings` allow) put
/// on every inventory it makes ([`Inventory::in_place`]): the platform offers, shows and asks for
/// only these verbs. An agent built without the `adopted.*` commands says nothing, and the platform
/// offers nothing at it.
#[must_use]
pub fn advertising(
    scanner: Arc<dyn Scanner>,
    set: &InPlaceSet,
    settings: &Settings,
) -> Arc<dyn Scanner> {
    advertising_under(scanner, set, settings, crate::link::signed_under)
}

/// [`advertising`], told what the scan's command was verified under by `signed_under`.
fn advertising_under(
    scanner: Arc<dyn Scanner>,
    set: &InPlaceSet,
    settings: &Settings,
    signed_under: SignedUnder,
) -> Arc<dyn Scanner> {
    Arc::new(Advertising {
        inner: scanner,
        set: set.clone(),
        signed_under,
        mode: settings.mode,
        // The handlers' own check ([`Adopted::new`]), which says in the log why a directory is
        // not used.
        state_dir: settings
            .state_dir
            .clone()
            .filter(|dir| files::check_dir(dir).is_ok()),
    })
}

/// A scanner that says what this node carries out in place on every inventory.
struct Advertising {
    inner: Arc<dyn Scanner>,
    set: InPlaceSet,
    /// What the scan's command was verified under.
    signed_under: SignedUnder,
    mode: Mode,
    /// A checked state directory.
    state_dir: Option<PathBuf>,
}

#[async_trait]
impl Scanner for Advertising {
    fn probes(&self) -> Vec<String> {
        self.inner.probes()
    }

    async fn scan(&self, request: &ScanRequest) -> Inventory {
        let mut inventory = self.inner.scan(request).await;
        let logged = self.state_dir.as_deref().is_some_and(Path::is_dir);
        let signed = (self.signed_under)().is_some();
        inventory.in_place = Some(offer(&self.set, self.mode, logged, signed));
        inventory
    }
}

/// Writes `map` to the file at `path`, atomically and owner-only.
async fn save(path: &Path, map: &Kept) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(map).map_err(|e| std::io::Error::other(e.to_string()))?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || files::write_private(&path, &bytes))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
}

/// A provider's answer as the command's outcome.
fn outcome(result: Result<Value, ActError>) -> Outcome {
    match result {
        Ok(value) => Outcome::Ok { value },
        Err(ActError::NotFound) => Outcome::error(
            ErrorCode::NOT_FOUND,
            "the adopted object is not at this place any more",
        ),
        Err(ActError::Unsupported(why)) => Outcome::error(ErrorCode::UNSUPPORTED, why),
        Err(ActError::Refused(why)) => Outcome::error(ErrorCode::FORBIDDEN, why),
        Err(ActError::Invalid(why)) => Outcome::error(ErrorCode::INVALID, why),
        Err(ActError::Failed {
            message,
            output_tail,
        }) => {
            let mut text = message;
            for line in output_tail {
                text.push('\n');
                text.push_str(&line);
            }
            Outcome::error(ErrorCode::FAILED, text)
        }
    }
}

/// The alias map in the file at `path`, with what it was verified under (nothing, for a file an
/// older agent wrote); an empty map when there is none or it is not a valid map (then the
/// platform sends it again).
fn load(path: &Path) -> Kept {
    let kept = match files::read_bounded(path, MAX_ALIASES_FILE) {
        Ok(Some(bytes)) => serde_json::from_slice::<Kept>(&bytes)
            .map_err(|e| e.to_string())
            .and_then(|kept| {
                kept.map
                    .validate()
                    .map(|()| kept)
                    .map_err(|e| e.to_string())
            }),
        Ok(None) => return Kept::default(),
        Err(e) => Err(e.to_string()),
    };
    kept.unwrap_or_else(|error| {
        tracing::warn!(%error, "the saved alias map was not loaded; the node acts on nothing until One sends it again");
        Kept::default()
    })
}

/// `adopted.aliases`.
struct Replace(Arc<Adopted>);

#[async_trait]
impl CommandHandler for Replace {
    async fn handle(&self, command: &Command) -> Outcome {
        self.0.replace(command).await
    }
}

/// `adopted.<verb>`.
struct Act(Arc<Adopted>, Verb);

#[async_trait]
impl CommandHandler for Act {
    async fn handle(&self, command: &Command) -> Outcome {
        self.0.act(self.1, command, crate::link::deadline()).await
    }
}

/// The handlers a node agent adds to act on adopted objects in place with the providers of
/// `set`, as `settings` allow: none when off; `adopted.aliases`, `adopted.status` and
/// `adopted.logs` to read; and the verbs that change something too in control mode. A new
/// alias map is checked against what `scanner` (the node's own) finds. The mode and the state
/// directory are said in the agent's log at start. The node's `inventory.scan` says what it
/// offers when its scanner is wrapped with [`advertising`] (with the same `set` and settings).
#[must_use]
pub fn handlers(set: InPlaceSet, scanner: Arc<dyn Scanner>, settings: Settings) -> Handlers {
    let Settings {
        mode,
        state_dir,
        rescan_after,
    } = settings;
    if mode == Mode::Off {
        tracing::info!(
            setting = SETTING,
            "adopted things: off (set it to `read` or `control` to let Ever One read or operate what was adopted on this server)"
        );
        return Handlers::new();
    }
    let mut adopted = Adopted::new(set, scanner, state_dir, mode);
    if let Some(rescan_after) = rescan_after {
        adopted.rescan_after = rescan_after;
    }
    let shared = Arc::new(adopted);
    let dir = shared.dir().map(Path::to_path_buf);
    match (mode, &dir) {
        (Mode::Control, Some(dir)) => tracing::info!(
            state_dir = %dir.display(),
            "adopted things: control (Ever One may start, stop, restart and reload what was adopted on this server; every change is logged to {ACTIONS_LOG}; only commands signed by the Ever One this node enrolled with are carried out)"
        ),
        (Mode::Control, None) => tracing::warn!(
            "adopted things: control, but there is no usable state directory: only reading is offered, and every change is refused until one exists (`ONE_AGENT_STATE`, owned by this agent's user and writable by nobody else)"
        ),
        _ => tracing::info!(
            state_dir = ?dir,
            "adopted things: read (Ever One may read the status and logs of what was adopted on this server)"
        ),
    }
    let mut handlers = Handlers::new().with(ALIASES_COMMAND, Arc::new(Replace(shared.clone())));
    for verb in mode.verbs() {
        handlers = handlers.with(&verb.command(), Arc::new(Act(shared.clone(), *verb)));
    }
    handlers
}

#[cfg(test)]
mod tests;
