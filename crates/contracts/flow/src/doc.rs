//! The workflow document `ever-flow/v1`: its types, parsing from JSON or YAML, the limits, the
//! canonical form and its hash, and the JSON Schema of the format.
//!
//! A document is data: a `name`, typed `inputs`, `triggers` (each a registered trigger kind with a
//! `filter`), `steps` keyed by id (each a registered step kind with `with` inputs, an optional
//! target `on`, a `timeout`, a `retry` and a canvas `layout`), and `edges` between steps (`when`
//! the source step succeeded, failed, either, or for an `if`-like step its `true` or `false`
//! branch). Unknown fields are refused at every level.
//!
//! # Canonical form
//!
//! One byte string per document, so two editors (and the console's TypeScript canonicaliser) that
//! mean the same document store the same bytes and the same `hash`:
//!
//! - object keys sorted by their bytes (every key is printable ASCII of at most 64 bytes, so byte
//!   order equals the editors' UTF-16 order); no insignificant whitespace;
//! - integers only, of at most 2^53 in size (a float is refused when the document is read);
//! - a member whose value is `null` is left out, and so are the document's own optional parts
//!   when absent or empty (`description`, `inputs`, `settings`, `triggers`, `edges`, a step's
//!   `with`, a trigger's `filter`, an input's `required: false`);
//! - `edges` sorted by `(from, to, when)`; `triggers` and every other array in document order;
//!   `steps` and `inputs` by id (they are objects);
//! - strings escaped as JSON does it: `"`, `\`, and control characters (`\b`, `\f`, `\n`, `\r`,
//!   `\t`, else `\u00xx` in lower case); everything else is written as UTF-8.
//!
//! `hash` is the lower-case hex SHA-256 of the canonical bytes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};

use crate::validate::{Problem, pointer};

/// The `schema` value of every document of this version.
pub const SCHEMA: &str = "ever-flow/v1";
/// The largest document, as text and as canonical bytes.
pub const MAX_BYTES: usize = 256 * 1024;
/// The most steps one document holds.
pub const MAX_STEPS: usize = 50;
/// The most triggers one document holds.
pub const MAX_TRIGGERS: usize = 10;
/// The most edges one document holds.
pub const MAX_EDGES: usize = 200;
/// The most inputs one document declares.
pub const MAX_INPUTS: usize = 30;
/// The longest object key anywhere in a document, in bytes.
pub const MAX_KEY_BYTES: usize = 64;
/// The largest integer (in size) a document may hold: 2^53, the largest every JSON reader keeps
/// exactly.
pub const MAX_INTEGER: u64 = 1 << 53;
/// The most attempts a step's `retry` may ask for.
pub const MAX_RETRY_ATTEMPTS: u32 = 5;
/// The longest `name`, in characters.
pub const MAX_NAME_CHARS: usize = 120;
/// The longest `description`, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
/// A run's deadline when `settings.timeout` is not set.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_hours(24);
/// The latest `settings.timeout` may be.
pub const MAX_TIMEOUT: Duration = Duration::from_hours(7 * 24);
/// The longest a trigger's `debounce` may be: a debounce gathers a burst of events; a longer wait
/// is a schedule. Well below the 31 days `flows` gives a bucket in all, so a hold keeps 30 of them.
pub const MAX_DEBOUNCE: Duration = Duration::from_hours(24);
/// How deep values may nest inside a document.
const MAX_DEPTH: usize = 32;
/// The most problems one read reports: the first ones, in order (as the console's reader does).
const MAX_PROBLEMS: usize = 50;

/// Adds `problem`, unless the read has [`MAX_PROBLEMS`] already.
fn report(problems: &mut Vec<Problem>, problem: Problem) {
    if problems.len() < MAX_PROBLEMS {
        problems.push(problem);
    }
}

/// `map`'s members in code point order (UTF-8 byte order), the order a read reports their problems
/// in, whatever order the map keeps (the console's reader sorts the same way, where a JSON object
/// read in a browser puts integer-like keys first).
fn in_order(map: &serde_json::Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut members: Vec<_> = map.iter().collect();
    members.sort_by(|a, b| a.0.cmp(b.0));
    members
}

/// A workflow document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    /// Always [`SCHEMA`].
    pub schema: String,
    /// What a person calls it.
    pub name: String,
    /// A sentence or two about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The values a run takes, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, Input>,
    /// How runs of this workflow behave.
    #[serde(default, skip_serializing_if = "Settings::is_empty")]
    pub settings: Settings,
    /// What starts a run, in the order a person wrote them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<Trigger>,
    /// The steps, by id.
    pub steps: BTreeMap<String, Step>,
    /// Which step follows which, and when.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<Edge>,
}

/// One value a run takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// What kind of value it is.
    #[serde(rename = "type")]
    pub kind: InputType,
    /// A run cannot start without it (unless it has a default).
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    /// What it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The value when a run gives none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// The allowed values of an `enum` input, in the order a form lists them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
}

/// The kinds of value an input takes. Never a secret: a document holds references, not values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputType {
    /// Text.
    String,
    /// An integer.
    Number,
    /// Yes or no.
    Boolean,
    /// One of `values`.
    Enum,
    /// A resource id of the workspace.
    Resource,
    /// An environment id.
    Environment,
    /// A node id.
    Node,
    /// A project id.
    Project,
}

impl InputType {
    /// The id on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Enum => "enum",
            Self::Resource => "resource",
            Self::Environment => "environment",
            Self::Node => "node",
            Self::Project => "project",
        }
    }
}

/// How runs of a workflow behave.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// What a new run does while another runs (default [`Concurrency::Queue`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<Concurrency>,
    /// A run's hard deadline (default `24h`, at most `7d`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<DurationText>,
    /// The only hosts an outbound step (`http_request`) may call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

impl Settings {
    /// Nothing is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.concurrency.is_none() && self.timeout.is_none() && self.hosts.is_empty()
    }

    /// The run deadline: `timeout` when it parses, else [`DEFAULT_TIMEOUT`].
    #[must_use]
    pub fn deadline(&self) -> Duration {
        self.timeout.map_or(DEFAULT_TIMEOUT, DurationText::duration)
    }
}

/// What a new run does while another run of the same workflow is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    /// Wait for its turn (the default).
    Queue,
    /// Runs still queued are canceled; the newest waits for the running one.
    OneAtATime,
    /// Recorded as skipped.
    SkipWhileRunning,
}

/// What starts a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    /// A registered trigger kind (`push`, `schedule`, `discovery.item.found`, …).
    pub kind: String,
    /// What the kind matches, against its filter schema.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub filter: Map<String, Value>,
    /// How long to gather events before one run starts (default: the kind's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debounce: Option<DurationText>,
    /// What happens to an event while its subject is held (a maintenance window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<HoldRule>,
}

/// What happens to an event while its subject is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldRule {
    /// Fire once when the hold ends.
    Release,
    /// Record the run as skipped.
    Drop,
}

/// One step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// A registered step kind (`deploy`, `check`, `if`, …).
    pub kind: String,
    /// What a person calls it here (default: the kind's sentence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// What it acts on, when the kind acts on something.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<Target>,
    /// Its inputs, against the kind's input schema; strings may hold placeholders.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub with: Map<String, Value>,
    /// How long it may take (default: the kind's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<DurationText>,
    /// Attempts after a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    /// Where the canvas draws it (the list editor keeps it untouched).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
}

/// What a step acts on: exactly one of these, by id or by placeholder.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// A resource.
    Resource(String),
    /// A node.
    Node(String),
    /// An environment.
    Environment(String),
    /// A project.
    Project(String),
}

impl Target {
    /// `resource`, `node`, `environment` or `project`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Resource(_) => "resource",
            Self::Node(_) => "node",
            Self::Environment(_) => "environment",
            Self::Project(_) => "project",
        }
    }

    /// The id (or the placeholder that resolves to it).
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Resource(id) | Self::Node(id) | Self::Environment(id) | Self::Project(id) => id,
        }
    }

    /// The same kind of target with another id (a resolved placeholder).
    #[must_use]
    pub fn with_id(&self, id: String) -> Self {
        match self {
            Self::Resource(_) => Self::Resource(id),
            Self::Node(_) => Self::Node(id),
            Self::Environment(_) => Self::Environment(id),
            Self::Project(_) => Self::Project(id),
        }
    }
}

/// Attempts after a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    /// How many attempts in all (at most [`MAX_RETRY_ATTEMPTS`]).
    pub attempts: u32,
    /// The wait before the second attempt, doubling after each (default `30s`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff: Option<DurationText>,
}

/// A duration as written in a document: digits and one unit of `s`, `m`, `h` or `d`
/// (`30s`, `20m`, `2h`, `7d`). Leading zeros are dropped in the canonical form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DurationText {
    duration: Duration,
    count: u64,
    unit: char,
}

impl DurationText {
    /// The duration.
    #[must_use]
    pub const fn duration(self) -> Duration {
        self.duration
    }

    /// Parses `text`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::try_from(text.to_owned()).ok()
    }
}

impl TryFrom<String> for DurationText {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let unit = text.chars().last().unwrap_or(' ');
        let count = text
            .get(..text.len().saturating_sub(1))
            .and_then(|digits| digits.parse::<u64>().ok());
        match (parse_duration(&text), count) {
            (Some(duration), Some(count)) => Ok(Self {
                duration,
                count,
                unit,
            }),
            _ => Err(format!(
                "`{text}` is not a duration (digits and one of s, m, h, d: `30s`, `2h`)"
            )),
        }
    }
}

impl From<DurationText> for String {
    fn from(value: DurationText) -> Self {
        format!("{}{}", value.count, value.unit)
    }
}

/// Where the canvas draws a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    /// From the left, in canvas units.
    pub x: i64,
    /// From the top, in canvas units.
    pub y: i64,
}

/// An edge: `to` may run once `from` settled the way `when` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    /// The step that settles first.
    pub from: String,
    /// The step that may run next.
    pub to: String,
    /// Which outcome of `from` fires the edge.
    pub when: When,
}

/// Which outcome of a step fires an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    /// It succeeded.
    Success,
    /// It failed (after its retries).
    Failure,
    /// It settled either way.
    Always,
    /// A branching step (an `if`) answered yes.
    True,
    /// A branching step answered no.
    False,
}

impl When {
    /// The id on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Always => "always",
            Self::True => "true",
            Self::False => "false",
        }
    }
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Parses a duration as documents write it: digits and one unit (`30s`, `20m`, `2h`, `7d`).
#[must_use]
pub fn parse_duration(text: &str) -> Option<Duration> {
    let unit = text.chars().last()?;
    let digits = text.get(..text.len().checked_sub(unit.len_utf8())?)?;
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let count: u64 = digits.parse().ok()?;
    let seconds = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return None,
    };
    count.checked_mul(seconds).map(Duration::from_secs)
}

/// How a document's text is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// JSON.
    Json,
    /// YAML (1.2; no aliases, string keys only).
    Yaml,
}

impl Format {
    /// JSON when the first character that is not whitespace is `{`, else YAML.
    #[must_use]
    pub fn detect(text: &str) -> Self {
        if text.trim_start().starts_with('{') {
            Self::Json
        } else {
            Self::Yaml
        }
    }
}

/// Reads a document written as JSON or YAML (detected by [`Format::detect`]).
///
/// # Errors
/// The problems that make it not a document: `limits.size`, and `schema` for text that does not
/// parse, a float, an integer over 2^53, a key that is not printable ASCII of at most 64 bytes, an
/// unknown field or a value of the wrong type (with the path of the object that holds it).
pub fn parse(text: &str) -> Result<Document, Vec<Problem>> {
    parse_as(text, Format::detect(text))
}

/// Reads a document written in `format`. See [`parse`].
///
/// # Errors
/// As [`parse`].
pub fn parse_as(text: &str, format: Format) -> Result<Document, Vec<Problem>> {
    if text.len() > MAX_BYTES {
        return Err(vec![Problem::new(
            "limits.size",
            "",
            format!(
                "the document is {} bytes; at most {MAX_BYTES} are allowed",
                text.len()
            ),
        )]);
    }
    let value = match format {
        Format::Json => serde_json::from_str::<Value>(text).map_err(|e| {
            vec![Problem::new(
                "schema",
                "",
                format!("the document is not valid JSON: {e}"),
            )]
        })?,
        Format::Yaml => yaml_to_value(text).map_err(|e| vec![Problem::new("schema", "", e)])?,
    };
    from_value(&value)
}

/// Reads a document from a JSON value (an API request's body).
///
/// # Errors
/// As [`parse`], without `limits.size` for the text (the canonical size is checked by the validator).
pub fn from_value(value: &Value) -> Result<Document, Vec<Problem>> {
    let mut problems = Vec::new();
    scan(value, "", 0, &mut problems);
    if !problems.is_empty() {
        return Err(problems);
    }
    let Value::Object(top) = value else {
        return Err(vec![Problem::new(
            "schema",
            "",
            "a workflow document is an object",
        )]);
    };
    for (key, _) in in_order(top) {
        if !TOP_LEVEL.contains(&key.as_str()) {
            report(
                &mut problems,
                Problem::new(
                    "schema",
                    pointer(&[key.as_str()]),
                    format!("unknown field `{key}`"),
                ),
            );
        }
    }
    match top.get("schema") {
        Some(Value::String(schema)) if schema == SCHEMA => {}
        Some(_) => report(
            &mut problems,
            Problem::new("schema", "/schema", format!("`schema` is \"{SCHEMA}\"")),
        ),
        None => report(
            &mut problems,
            Problem::new(
                "schema",
                "",
                format!("missing field `schema` (\"{SCHEMA}\")"),
            ),
        ),
    }
    let name = match top.get("name") {
        Some(Value::String(name)) => name.clone(),
        Some(_) => {
            report(
                &mut problems,
                Problem::new("schema", "/name", "`name` is text"),
            );
            String::new()
        }
        None => {
            report(
                &mut problems,
                Problem::new("schema", "", "missing field `name`"),
            );
            String::new()
        }
    };
    let description = match top.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            report(
                &mut problems,
                Problem::new("schema", "/description", "`description` is text"),
            );
            None
        }
    };
    let inputs = part_map::<Input>(top.get("inputs"), "inputs", &mut problems);
    let settings = part::<Settings>(top.get("settings"), "/settings", &mut problems);
    let triggers = part_list::<Trigger>(top.get("triggers"), "triggers", &mut problems);
    if top.get("steps").is_none() {
        report(
            &mut problems,
            Problem::new("schema", "", "missing field `steps`"),
        );
    }
    let steps = part_map::<Step>(top.get("steps"), "steps", &mut problems);
    let edges = part_list::<Edge>(top.get("edges"), "edges", &mut problems);
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(Document {
        schema: SCHEMA.to_owned(),
        name,
        description,
        inputs,
        settings: settings.unwrap_or_default(),
        triggers,
        steps,
        edges,
    })
}

const TOP_LEVEL: &[&str] = &[
    "schema",
    "name",
    "description",
    "inputs",
    "settings",
    "triggers",
    "steps",
    "edges",
];

fn serde_problem(path: String, error: &serde_json::Error) -> Problem {
    Problem::new("schema", path, error.to_string())
}

/// Why `given` is not written in the document's form, compared with what it read back to (`read`),
/// or `None`. Serde reads a struct written as a list and a word (a unit variant) written as
/// `{"word": null}`, which the console's reader refuses; so does the server, at the path of the
/// part that holds it, as for any other wrong type.
fn misshapen(given: &Value, read: &Value) -> Option<&'static str> {
    match (given, read) {
        (Value::Array(_), Value::Object(_)) => {
            Some("an object is written as an object, not a list")
        }
        (Value::Object(_), Value::String(_)) => Some("a word is written as text, not an object"),
        (Value::Object(given), Value::Object(read)) => given
            .iter()
            .find_map(|(key, item)| read.get(key).and_then(|back| misshapen(item, back))),
        (Value::Array(given), Value::Array(read)) => given
            .iter()
            .zip(read)
            .find_map(|(item, back)| misshapen(item, back)),
        _ => None,
    }
}

/// `value` read as a `T`, or the problem at `path`: serde's refusal, or a part not written in the
/// document's form ([`misshapen`]).
fn read_part<T: serde::de::DeserializeOwned + Serialize>(
    value: &Value,
    path: impl Fn() -> String,
) -> Result<T, Problem> {
    let parsed =
        serde_json::from_value::<T>(value.clone()).map_err(|e| serde_problem(path(), &e))?;
    match serde_json::to_value(&parsed) {
        Ok(back) => match misshapen(value, &back) {
            Some(why) => Err(Problem::new("schema", path(), why)),
            None => Ok(parsed),
        },
        Err(e) => Err(serde_problem(path(), &e)),
    }
}

fn part<T: serde::de::DeserializeOwned + Serialize>(
    value: Option<&Value>,
    path: &str,
    problems: &mut Vec<Problem>,
) -> Option<T> {
    match value {
        None | Some(Value::Null) => None,
        Some(value) => match read_part::<T>(value, || path.to_owned()) {
            Ok(parsed) => Some(parsed),
            Err(problem) => {
                report(problems, problem);
                None
            }
        },
    }
}

fn part_map<T: serde::de::DeserializeOwned + Serialize>(
    value: Option<&Value>,
    field: &str,
    problems: &mut Vec<Problem>,
) -> BTreeMap<String, T> {
    let mut out = BTreeMap::new();
    match value {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, item) in in_order(map) {
                if item.is_null() {
                    continue;
                }
                match read_part::<T>(item, || pointer(&[field, key.as_str()])) {
                    Ok(parsed) => {
                        out.insert(key.clone(), parsed);
                    }
                    Err(problem) => report(problems, problem),
                }
            }
        }
        Some(_) => report(
            problems,
            Problem::new(
                "schema",
                pointer(&[field]),
                format!("`{field}` is an object"),
            ),
        ),
    }
    out
}

fn part_list<T: serde::de::DeserializeOwned + Serialize>(
    value: Option<&Value>,
    field: &str,
    problems: &mut Vec<Problem>,
) -> Vec<T> {
    let mut out = Vec::new();
    match value {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                match read_part::<T>(item, || pointer(&[field, &index.to_string()])) {
                    Ok(parsed) => out.push(parsed),
                    Err(problem) => report(problems, problem),
                }
            }
        }
        Some(_) => report(
            problems,
            Problem::new("schema", pointer(&[field]), format!("`{field}` is a list")),
        ),
    }
    out
}

/// Every place `value` breaks the canonical form's rules on values: floats, integers over 2^53,
/// keys that are not printable ASCII of 1 to 64 bytes, and nesting deeper than 32.
pub(crate) fn scan(value: &Value, path: &str, depth: usize, problems: &mut Vec<Problem>) {
    if problems.len() >= MAX_PROBLEMS {
        return;
    }
    if depth > MAX_DEPTH {
        report(
            problems,
            Problem::new(
                "schema",
                path,
                format!("values nest deeper than {MAX_DEPTH} levels"),
            ),
        );
        return;
    }
    match value {
        Value::Number(number) => {
            if let Some(why) = number_problem(number) {
                report(problems, Problem::new("schema", path, why));
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                scan(item, &format!("{path}/{index}"), depth + 1, problems);
            }
        }
        Value::Object(map) => {
            for (key, item) in in_order(map) {
                if problems.len() >= MAX_PROBLEMS {
                    return;
                }
                let here = format!("{path}/{}", escape_token(key));
                if !key_is_valid(key) {
                    report(
                        problems,
                        Problem::new(
                            "schema",
                            here.clone(),
                            format!(
                                "keys are printable ASCII of 1 to {MAX_KEY_BYTES} bytes: `{}` is not",
                                key.escape_default()
                            ),
                        ),
                    );
                } else if key.contains("{{") {
                    // Only values are filled in: a key is what it says, never a placeholder or a
                    // variable reference (`${{ secrets.NAME }}`).
                    report(
                        problems,
                        Problem::new(
                            "schema",
                            here.clone(),
                            "a key may not hold a placeholder or variable syntax (`{{`, `${{`)",
                        ),
                    );
                }
                scan(item, &here, depth + 1, problems);
            }
        }
        // Postgres keeps documents as `jsonb`, which cannot hold a NUL character.
        Value::String(text) if text.contains('\0') => {
            report(
                problems,
                Problem::new("schema", path, "text may not hold a NUL character"),
            );
        }
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

fn number_problem(number: &Number) -> Option<String> {
    if let Some(n) = number.as_i64() {
        return (n.unsigned_abs() > MAX_INTEGER)
            .then(|| format!("{n} is larger than 2^53; documents hold integers up to 2^53"));
    }
    if let Some(n) = number.as_u64() {
        return (n > MAX_INTEGER)
            .then(|| format!("{n} is larger than 2^53; documents hold integers up to 2^53"));
    }
    Some(format!(
        "{number} is not an integer; documents hold integers only (write a duration or text)"
    ))
}

/// Whether `key` may be an object key in a document: printable ASCII, 1 to 64 bytes.
#[must_use]
pub fn key_is_valid(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_BYTES && key.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn escape_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Reads YAML text into a JSON value, event by event with a stack of its own: no recursion, and a
/// refusal as soon as the text uses an anchor, an alias or a tag, or nests deeper than
/// [`MAX_DEPTH`]. The loader of `yaml-rust2` resolves an alias by copying what its anchor holds, so
/// a few lines of nested aliases would expand to billions of nodes before any limit is checked,
/// and it descends recursively; neither happens here.
fn yaml_to_value(text: &str) -> Result<Value, String> {
    use yaml_rust2::Yaml;
    use yaml_rust2::parser::{Event, Parser};
    use yaml_rust2::scanner::TScalarStyle;

    enum Frame {
        Seq(Vec<Value>),
        Map(Map<String, Value>, Option<String>),
    }

    fn scalar(text: String, style: TScalarStyle) -> Result<Value, String> {
        if style != TScalarStyle::Plain {
            return Ok(Value::String(text));
        }
        Ok(match Yaml::from_str(&text) {
            Yaml::Null => Value::Null,
            Yaml::Boolean(b) => Value::Bool(b),
            Yaml::Integer(i) => Value::Number(i.into()),
            // Kept as a number so the value scan refuses it with the same words as JSON's.
            Yaml::Real(real) => real
                .parse::<f64>()
                .ok()
                .and_then(Number::from_f64)
                .map(Value::Number)
                .ok_or_else(|| format!("`{real}` is not a number a document can hold"))?,
            _ => Value::String(text),
        })
    }

    fn place(value: Value, stack: &mut [Frame], root: &mut Option<Value>) -> Result<(), String> {
        match stack.last_mut() {
            None if root.is_none() => *root = Some(value),
            None => return Err("expected exactly one YAML document".to_owned()),
            Some(Frame::Seq(items)) => items.push(value),
            Some(Frame::Map(map, pending)) => {
                let key = pending
                    .take()
                    .ok_or_else(|| "a YAML mapping value has no key".to_owned())?;
                map.insert(key, value);
            }
        }
        Ok(())
    }

    let mut parser = Parser::new_from_str(text);
    let mut stack: Vec<Frame> = Vec::new();
    let mut root: Option<Value> = None;
    let mut documents = 0_u32;
    loop {
        let (event, _) = parser
            .next_token()
            .map_err(|e| format!("not valid YAML: {e}"))?;
        let opening = matches!(event, Event::SequenceStart(..) | Event::MappingStart(..));
        if opening && stack.len() >= MAX_DEPTH {
            return Err(format!("values nest deeper than {MAX_DEPTH} levels"));
        }
        let awaiting_key = matches!(stack.last(), Some(Frame::Map(_, None)));
        match event {
            Event::StreamEnd => break,
            Event::Nothing | Event::StreamStart | Event::DocumentEnd => {}
            Event::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return Err("expected exactly one YAML document".to_owned());
                }
            }
            Event::Alias(_) => return Err("YAML aliases are not supported".to_owned()),
            Event::Scalar(_, _, anchor, _)
            | Event::SequenceStart(anchor, _)
            | Event::MappingStart(anchor, _)
                if anchor != 0 =>
            {
                return Err("YAML anchors are not supported".to_owned());
            }
            Event::Scalar(_, _, _, Some(_))
            | Event::SequenceStart(_, Some(_))
            | Event::MappingStart(_, Some(_)) => {
                return Err("YAML tags are not supported".to_owned());
            }
            Event::Scalar(text, style, ..) if awaiting_key => {
                let Value::String(key) = scalar(text.clone(), style)? else {
                    return Err(format!("YAML keys must be text: `{text}` is not"));
                };
                if let Some(Frame::Map(_, pending)) = stack.last_mut() {
                    *pending = Some(key);
                }
            }
            Event::SequenceStart(..) | Event::MappingStart(..) if awaiting_key => {
                return Err("YAML keys must be text".to_owned());
            }
            Event::Scalar(text, style, ..) => place(scalar(text, style)?, &mut stack, &mut root)?,
            Event::SequenceStart(..) => stack.push(Frame::Seq(Vec::new())),
            Event::MappingStart(..) => stack.push(Frame::Map(Map::new(), None)),
            Event::SequenceEnd | Event::MappingEnd => {
                let value = match stack.pop() {
                    Some(Frame::Seq(items)) => Value::Array(items),
                    Some(Frame::Map(map, None)) => Value::Object(map),
                    _ => return Err("the YAML ends a collection it did not start".to_owned()),
                };
                place(value, &mut stack, &mut root)?;
            }
        }
    }
    root.ok_or_else(|| "expected exactly one YAML document".to_owned())
}

impl Document {
    /// The document as the canonical JSON value: optional parts left out when absent or empty,
    /// `null` members dropped, `edges` sorted by `(from, to, when)`.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut sorted = self.clone();
        sorted.edges.sort_by(|a, b| {
            (a.from.as_str(), a.to.as_str(), a.when.as_str()).cmp(&(
                b.from.as_str(),
                b.to.as_str(),
                b.when.as_str(),
            ))
        });
        let mut value = serde_json::to_value(&sorted).unwrap_or_default();
        drop_nulls(&mut value);
        value
    }

    /// The canonical bytes (see the module documentation).
    #[must_use]
    pub fn canonical(&self) -> Vec<u8> {
        canonical_bytes(&self.to_value())
    }

    /// The canonical bytes as text.
    #[must_use]
    pub fn canonical_text(&self) -> String {
        let mut out = String::new();
        write_canonical(&self.to_value(), &mut out);
        out
    }

    /// The lower-case hex SHA-256 of the canonical bytes.
    #[must_use]
    pub fn hash(&self) -> String {
        hash_bytes(&self.canonical())
    }

    /// The document as YAML (for `flows.export`): the canonical value, keys sorted, two-space
    /// indent. Reading it back gives the same canonical bytes.
    #[must_use]
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        yaml::write(&self.to_value(), 0, &mut out);
        out
    }

    /// Every step kind the document uses, sorted, once each.
    #[must_use]
    pub fn step_kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.steps.values().map(|s| s.kind.clone()).collect();
        kinds.sort();
        kinds.dedup();
        kinds
    }

    /// Every trigger kind the document uses, sorted, once each.
    #[must_use]
    pub fn trigger_kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.triggers.iter().map(|t| t.kind.clone()).collect();
        kinds.sort();
        kinds.dedup();
        kinds
    }
}

fn drop_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, item| !item.is_null());
            for item in map.values_mut() {
                drop_nulls(item);
            }
        }
        Value::Array(items) => {
            for item in items {
                drop_nulls(item);
            }
        }
        _ => {}
    }
}

/// The canonical bytes of any JSON value: keys sorted by their bytes, `null` members left out, no
/// whitespace. Arrays keep their order (a document's edges are sorted by [`Document::to_value`]).
#[must_use]
pub fn canonical_bytes(value: &Value) -> Vec<u8> {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out.into_bytes()
}

/// The lower-case hex SHA-256 of `bytes`.
#[must_use]
pub fn hash_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut members: Vec<(&String, &Value)> =
                map.iter().filter(|(_, item)| !item.is_null()).collect();
            members.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push('{');
            for (index, (key, item)) in members.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_canonical(item, out);
            }
            out.push('}');
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

mod yaml {
    //! A small YAML writer for the canonical value (block style; strings always quoted as JSON
    //! strings, which YAML 1.2 reads the same way).

    use std::fmt::Write as _;

    use serde_json::Value;

    pub(super) fn write(value: &Value, indent: usize, out: &mut String) {
        match value {
            Value::Object(map) if !map.is_empty() => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
                for key in keys {
                    let item = &map[key.as_str()];
                    pad(indent, out);
                    quoted(key, out);
                    out.push(':');
                    block(item, indent, out);
                }
            }
            Value::Array(items) if !items.is_empty() => {
                for item in items {
                    pad(indent, out);
                    out.push('-');
                    block(item, indent, out);
                }
            }
            scalar => {
                pad(indent, out);
                inline(scalar, out);
                out.push('\n');
            }
        }
    }

    fn block(item: &Value, indent: usize, out: &mut String) {
        match item {
            Value::Object(map) if !map.is_empty() => {
                out.push('\n');
                write(item, indent + 2, out);
            }
            Value::Array(items) if !items.is_empty() => {
                out.push('\n');
                write(item, indent + 2, out);
            }
            scalar => {
                out.push(' ');
                inline(scalar, out);
                out.push('\n');
            }
        }
    }

    fn inline(value: &Value, out: &mut String) {
        match value {
            Value::Object(_) => out.push_str("{}"),
            Value::Array(_) => out.push_str("[]"),
            Value::String(text) => quoted(text, out),
            other => out.push_str(&other.to_string()),
        }
    }

    /// A YAML double-quoted scalar: JSON's escapes, plus DEL and the C1 controls, which YAML
    /// does not allow unescaped.
    fn quoted(text: &str, out: &mut String) {
        let mut json = String::new();
        super::write_string(text, &mut json);
        for c in json.chars() {
            if ('\u{7f}'..='\u{9f}').contains(&c) {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            } else {
                out.push(c);
            }
        }
    }

    fn pad(indent: usize, out: &mut String) {
        for _ in 0..indent {
            out.push(' ');
        }
    }
}

/// The JSON Schema of `ever-flow/v1` (draft 2020-12). Committed as `schema/ever-flow-v1.json`;
/// a test keeps the file equal to this. Step `with` and trigger `filter` are objects here: each
/// kind's own schema (`flows.kinds`) describes them.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one schema, written out in the order of the types"
)]
pub fn json_schema() -> Value {
    let id = format!("^[a-z][a-z0-9_]{{0,{}}}$", crate::step::MAX_ID_CHARS - 1);
    let duration = "^[0-9]{1,9}[smhd]$";
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": SCHEMA,
        "description": "An Ever One workflow: triggers, steps keyed by id, and edges between steps. Unknown fields are refused; integers only; keys are printable ASCII of at most 64 bytes.",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema", "name", "steps"],
        "properties": {
            "schema": { "const": SCHEMA },
            "name": { "type": "string", "minLength": 1, "maxLength": MAX_NAME_CHARS },
            "description": { "type": "string", "maxLength": MAX_DESCRIPTION_CHARS },
            "inputs": {
                "type": "object",
                "maxProperties": MAX_INPUTS,
                "propertyNames": { "pattern": id },
                "additionalProperties": { "$ref": "#/$defs/input" }
            },
            "settings": { "$ref": "#/$defs/settings" },
            "triggers": { "type": "array", "maxItems": MAX_TRIGGERS, "items": { "$ref": "#/$defs/trigger" } },
            "steps": {
                "type": "object",
                "minProperties": 1,
                "maxProperties": MAX_STEPS,
                "propertyNames": { "pattern": id },
                "additionalProperties": { "$ref": "#/$defs/step" }
            },
            "edges": { "type": "array", "maxItems": MAX_EDGES, "items": { "$ref": "#/$defs/edge" } }
        },
        "$defs": {
            "duration": { "type": "string", "pattern": duration },
            "input": {
                "type": "object",
                "additionalProperties": false,
                "required": ["type"],
                "properties": {
                    "type": { "enum": ["string", "number", "boolean", "enum", "resource", "environment", "node", "project"] },
                    "required": { "type": "boolean" },
                    "description": { "type": "string" },
                    "default": {},
                    "values": { "type": "array", "items": { "type": "string" } }
                }
            },
            "settings": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "concurrency": { "enum": ["queue", "one_at_a_time", "skip_while_running"] },
                    "timeout": { "$ref": "#/$defs/duration" },
                    "hosts": { "type": "array", "items": { "type": "string" } }
                }
            },
            "trigger": {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind"],
                "properties": {
                    "kind": { "type": "string", "pattern": "^[a-z][a-z0-9_]*(\\.[a-z][a-z0-9_]*)*$" },
                    "filter": { "type": "object" },
                    "debounce": { "$ref": "#/$defs/duration" },
                    "hold": { "enum": ["release", "drop"] }
                }
            },
            "target": {
                "type": "object",
                "minProperties": 1,
                "maxProperties": 1,
                "additionalProperties": false,
                "properties": {
                    "resource": { "type": "string" },
                    "node": { "type": "string" },
                    "environment": { "type": "string" },
                    "project": { "type": "string" }
                }
            },
            "step": {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind"],
                "properties": {
                    "kind": { "type": "string", "pattern": id },
                    "name": { "type": "string" },
                    "on": { "$ref": "#/$defs/target" },
                    "with": { "type": "object" },
                    "timeout": { "$ref": "#/$defs/duration" },
                    "retry": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["attempts"],
                        "properties": {
                            "attempts": { "type": "integer", "minimum": 1, "maximum": MAX_RETRY_ATTEMPTS },
                            "backoff": { "$ref": "#/$defs/duration" }
                        }
                    },
                    "layout": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["x", "y"],
                        "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } }
                    }
                }
            },
            "edge": {
                "type": "object",
                "additionalProperties": false,
                "required": ["from", "to", "when"],
                "properties": {
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "when": { "enum": ["success", "failure", "always", "true", "false"] }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{Document, Format, canonical_bytes, parse, parse_as, parse_duration};
    use serde_json::json;
    use std::time::Duration;

    const SAMPLE: &str = r#"{ "schema": "ever-flow/v1", "name": "Deploy main safely",
      "inputs": { "app": { "type": "resource", "required": true } },
      "settings": { "concurrency": "queue", "timeout": "2h" },
      "triggers": [ { "kind": "push", "filter": { "resource": "{{inputs.app}}", "branch": "main" }, "debounce": "30s" } ],
      "steps": {
        "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" }, "with": { "commit": "{{trigger.commit}}" },
                    "timeout": "20m", "retry": { "attempts": 2, "backoff": "30s" } },
        "check": { "kind": "check", "with": { "for": "2m", "http": { "url": "{{steps.deploy.address}}", "expect": "2xx" } } },
        "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" }, "with": { "scope": "databases" } }
      },
      "edges": [ { "from": "deploy", "to": "check", "when": "success" }, { "from": "backup", "to": "deploy", "when": "success" } ] }"#;

    fn sample() -> Document {
        parse(SAMPLE).unwrap()
    }

    #[test]
    fn durations_are_digits_and_one_unit() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_hours(2)));
        assert_eq!(parse_duration("7d"), Some(Duration::from_hours(7 * 24)));
        for bad in ["", "s", "30", "1.5h", "-1m", "30 s", "2w", "1234567890s"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_hash_is_stable_under_key_order_and_whitespace() {
        let a = sample();
        // The same document with keys reordered, whitespace changed and edges swapped.
        let b = parse(
            r#"{"edges":[{"when":"success","to":"deploy","from":"backup"},{"to":"check","from":"deploy","when":"success"}],
            "steps":{"backup":{"with":{"scope":"databases"},"on":{"resource":"{{inputs.app}}"},"kind":"backup"},
            "check":{"with":{"http":{"expect":"2xx","url":"{{steps.deploy.address}}"},"for":"2m"},"kind":"check"},
            "deploy":{"retry":{"backoff":"30s","attempts":2},"timeout":"20m","with":{"commit":"{{trigger.commit}}"},"on":{"resource":"{{inputs.app}}"},"kind":"deploy"}},
            "triggers":[{"debounce":"30s","filter":{"branch":"main","resource":"{{inputs.app}}"},"kind":"push"}],
            "settings":{"timeout":"2h","concurrency":"queue"},"inputs":{"app":{"required":true,"type":"resource"}},
            "name":"Deploy main safely","schema":"ever-flow/v1"}"#,
        )
        .unwrap();
        assert_eq!(a.canonical(), b.canonical());
        assert_eq!(a.hash(), b.hash());
        // Control: one changed value changes the hash.
        let c = parse(&SAMPLE.replace("\"main\"", "\"release\"")).unwrap();
        assert_ne!(a.hash(), c.hash());
    }

    #[test]
    fn the_canonical_bytes_read_back_to_the_same_bytes() {
        let doc = sample();
        let bytes = doc.canonical();
        let again = parse(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert_eq!(again.canonical(), bytes);
        assert!(!bytes.contains(&b'\n'), "no whitespace between tokens");
        // YAML export reads back to the same bytes too.
        let yaml = doc.to_yaml();
        let from_yaml = parse_as(&yaml, Format::Yaml).unwrap();
        assert_eq!(from_yaml.canonical(), bytes, "{yaml}");
    }

    #[test]
    fn empty_parts_and_nulls_are_the_same_as_absent() {
        let bare =
            parse(r#"{"schema":"ever-flow/v1","name":"n","steps":{"a":{"kind":"wait"}}}"#).unwrap();
        let padded = parse(
            r#"{"schema":"ever-flow/v1","name":"n","description":null,"inputs":{},"settings":{},
               "triggers":[],"edges":[],"steps":{"a":{"kind":"wait","with":{},"name":null}}}"#,
        )
        .unwrap();
        assert_eq!(bare.canonical(), padded.canonical());
        assert_eq!(
            String::from_utf8(bare.canonical()).unwrap(),
            r#"{"name":"n","schema":"ever-flow/v1","steps":{"a":{"kind":"wait"}}}"#
        );
    }

    #[test]
    fn a_float_or_a_non_ascii_key_or_a_huge_integer_is_refused() {
        let float = SAMPLE.replace("\"attempts\": 2", "\"attempts\": 2.5");
        let problems = parse(&float).unwrap_err();
        assert_eq!(problems[0].code, "schema");
        assert_eq!(problems[0].path, "/steps/deploy/retry/attempts");
        let key = SAMPLE.replace("\"scope\"", "\"sc\u{f6}pe\"");
        let problems = parse(&key).unwrap_err();
        assert_eq!(problems[0].path, "/steps/backup/with/sc\u{f6}pe");
        let huge = SAMPLE.replace("\"attempts\": 2", "\"attempts\": 9007199254740993");
        assert!(parse(&huge).is_err());
        // Controls: 2^53 itself, and a long ASCII key of 64 bytes, are fine.
        let edge = SAMPLE.replace(
            "\"scope\": \"databases\"",
            &format!("\"{}\": 9007199254740992", "k".repeat(64)),
        );
        assert!(parse(&edge).is_ok());
        let long = SAMPLE.replace("\"scope\"", &format!("\"{}\"", "k".repeat(65)));
        assert!(parse(&long).is_err());
        // YAML floats are refused the same way.
        // A NUL character cannot be stored (jsonb).
        let nul = SAMPLE.replace("\"databases\"", "\"data\\u0000bases\"");
        assert_eq!(parse(&nul).unwrap_err()[0].path, "/steps/backup/with/scope");
        let yaml = "schema: ever-flow/v1\nname: n\nsteps:\n  a:\n    kind: wait\n    with:\n      n: 1.5\n";
        assert_eq!(parse(yaml).unwrap_err()[0].path, "/steps/a/with/n");
    }

    #[test]
    fn unknown_fields_are_refused_with_their_path() {
        let problems = parse(&SAMPLE.replace(
            "\"timeout\": \"20m\"",
            "\"timeout\": \"20m\", \"surprise\": 1",
        ))
        .unwrap_err();
        assert_eq!(problems[0].code, "schema");
        assert_eq!(problems[0].path, "/steps/deploy");
        assert!(
            problems[0].message.contains("surprise"),
            "{}",
            problems[0].message
        );
        let top = parse(&SAMPLE.replacen('{', "{ \"extra\": true,", 1)).unwrap_err();
        assert_eq!(top[0].path, "/extra");
        // Two targets at once are refused.
        let two = SAMPLE.replace(
            "\"on\": { \"resource\": \"{{inputs.app}}\" }, \"with\": { \"scope\"",
            "\"on\": { \"resource\": \"a\", \"node\": \"b\" }, \"with\": { \"scope\"",
        );
        assert_eq!(parse(&two).unwrap_err()[0].path, "/steps/backup");
        // A malformed duration is refused where it is written.
        let bad = SAMPLE.replace("\"backoff\": \"30s\"", "\"backoff\": \"soon\"");
        assert_eq!(parse(&bad).unwrap_err()[0].path, "/steps/deploy");
    }

    /// A part is read in the document's form only, as the console's reader reads it. A struct
    /// written as a list (a step, an edge, the settings, an input) and a word written as `{"word":
    /// null}` (an edge's `when`, the concurrency, an input's type) are refused at the path of the
    /// part that holds them; serde alone would read both. Control: the sample reads.
    #[test]
    fn a_part_not_written_in_the_documents_form_is_refused() {
        assert!(parse(SAMPLE).is_ok());
        for (from, to, path) in [
            (
                "\"check\": { \"kind\": \"check\", \"with\": { \"for\": \"2m\", \"http\": { \"url\": \"{{steps.deploy.address}}\", \"expect\": \"2xx\" } } }",
                "\"check\": [\"check\"]",
                "/steps/check",
            ),
            (
                "{ \"from\": \"deploy\", \"to\": \"check\", \"when\": \"success\" }",
                "[\"deploy\", \"check\", \"success\"]",
                "/edges/0",
            ),
            (
                "{ \"from\": \"deploy\", \"to\": \"check\", \"when\": \"success\" }",
                "{ \"from\": \"deploy\", \"to\": \"check\", \"when\": { \"success\": null } }",
                "/edges/0",
            ),
            (
                "\"concurrency\": \"queue\"",
                "\"concurrency\": { \"queue\": null }",
                "/settings",
            ),
            (
                "\"app\": { \"type\": \"resource\", \"required\": true }",
                "\"app\": { \"type\": { \"resource\": null }, \"required\": true }",
                "/inputs/app",
            ),
            (
                "\"retry\": { \"attempts\": 2, \"backoff\": \"30s\" }",
                "\"retry\": [2, \"30s\"]",
                "/steps/deploy",
            ),
        ] {
            assert_eq!(SAMPLE.matches(from).count(), 1, "{from}");
            let problems = parse(&SAMPLE.replace(from, to))
                .map(|_| ())
                .expect_err(&format!("{to}: read"));
            assert_eq!(
                (problems[0].code.as_str(), problems[0].path.as_str()),
                ("schema", path),
                "{to}: {problems:?}"
            );
        }
    }

    /// `-0` is refused where it is, as the console refuses it; a reader that took it for the
    /// integer 0 (a JSON number kept as its text) would accept it. Control: `0` reads.
    #[test]
    fn a_negative_zero_is_refused_where_it_is() {
        let zero = SAMPLE.replace("\"attempts\": 2", "\"attempts\": -0");
        let problems = parse(&zero).map(|_| ()).unwrap_err();
        assert_eq!(problems[0].path, "/steps/deploy/retry/attempts");
        assert!(
            parse(&SAMPLE.replace("\"attempts\": 2", "\"attempts\": 0")).is_ok(),
            "control"
        );
    }

    #[test]
    fn yaml_and_json_read_to_the_same_document() {
        let yaml = r#"
schema: ever-flow/v1
name: Deploy main safely
inputs:
  app: { type: resource, required: true }
settings: { concurrency: queue, timeout: 2h }
triggers:
  - kind: push
    filter: { resource: "{{inputs.app}}", branch: main }
    debounce: 30s
steps:
  deploy:
    kind: deploy
    on: { resource: "{{inputs.app}}" }
    with: { commit: "{{trigger.commit}}" }
    timeout: 20m
    retry: { attempts: 2, backoff: 30s }
  check:
    kind: check
    with: { for: 2m, http: { url: "{{steps.deploy.address}}", expect: 2xx } }
  backup:
    kind: backup
    on: { resource: "{{inputs.app}}" }
    with: { scope: databases }
edges:
  - { from: deploy, to: check, when: success }
  - { from: backup, to: deploy, when: success }
"#;
        assert_eq!(parse(yaml).unwrap().hash(), sample().hash());
    }

    /// A valid YAML document whose step `with` holds `with` (indented under `with:`).
    fn yaml_doc(with: &str) -> String {
        format!("schema: ever-flow/v1\nname: n\nsteps:\n  a:\n    kind: wait\n    with:\n{with}")
    }

    #[test]
    fn yaml_anchors_aliases_and_tags_are_refused_while_reading() {
        use std::fmt::Write as _;
        // Control: the document without them reads.
        assert!(parse(&yaml_doc("      x: 1\n      y: 1\n")).is_ok());
        let aliased = parse(&yaml_doc("      x: &v 1\n      y: *v\n")).unwrap_err();
        assert!(aliased[0].message.contains("anchors"), "{aliased:?}");
        let alias_only = parse(&yaml_doc("      y: *v\n")).unwrap_err();
        assert!(
            alias_only[0].message.contains("not valid YAML")
                || alias_only[0].message.contains("aliases")
        );
        let tagged = parse(&yaml_doc("      x: !!str 1\n")).unwrap_err();
        assert!(tagged[0].message.contains("tags"), "{tagged:?}");
        // Nested aliases that a copying loader expands to 9^10 nodes are refused at once.
        let mut laughs =
            String::from("      l0: &l0 [lol, lol, lol, lol, lol, lol, lol, lol, lol]\n");
        for i in 1..10 {
            let p = i - 1;
            let row = vec![format!("*l{p}"); 9].join(", ");
            let _ = writeln!(laughs, "      l{i}: &l{i} [{row}]");
        }
        let started = std::time::Instant::now();
        let refused = parse(&yaml_doc(&laughs)).unwrap_err();
        assert!(started.elapsed().as_secs() < 2, "refused before expanding");
        assert!(refused[0].message.contains("anchors"), "{refused:?}");
        // One document only (control: the single document reads).
        let one = yaml_doc("      x: 1\n");
        assert!(parse(&one).is_ok());
        assert!(parse(&format!("---\n{one}---\n{one}")).is_err());
    }

    #[test]
    fn yaml_nesting_stops_at_the_depth_limit_while_reading() {
        // Flow style: 20 levels inside `with` read (control), 40 are refused.
        let flow = |n: usize| yaml_doc(&format!("      x: {}1{}\n", "[".repeat(n), "]".repeat(n)));
        assert!(parse(&flow(20)).is_ok());
        let deep = parse(&flow(40)).unwrap_err();
        assert!(deep[0].message.contains("deeper"), "{deep:?}");
        // Block style (`- - - - …`), far deeper than a recursive loader's stack allows.
        let block = |n: usize| yaml_doc(&format!("      x:\n        {}1\n", "- ".repeat(n)));
        assert!(parse(&block(10)).is_ok());
        let deep = parse(&block(100_000)).unwrap_err();
        assert!(deep[0].message.contains("deeper"), "{deep:?}");
    }

    #[test]
    fn strings_are_escaped_as_json_does() {
        let value =
            json!({ "b": "line\nbreak \"q\" \\ \u{1} \u{7f} é", "a": null, "c": [null, 1] });
        assert_eq!(
            String::from_utf8(canonical_bytes(&value)).unwrap(),
            "{\"b\":\"line\\nbreak \\\"q\\\" \\\\ \\u0001 \u{7f} é\",\"c\":[null,1]}"
        );
    }

    #[test]
    fn a_document_over_the_size_limit_is_refused_before_it_is_read() {
        let big = format!("{{\"x\":\"{}\"}}", "a".repeat(super::MAX_BYTES));
        assert_eq!(parse(&big).unwrap_err()[0].code, "limits.size");
    }

    #[test]
    fn the_committed_schema_is_the_generated_one() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/ever-flow-v1.json");
        let generated = format!(
            "{}\n",
            serde_json::to_string_pretty(&super::json_schema()).unwrap()
        );
        if std::env::var_os("EVER_FLOW_BLESS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &generated).unwrap();
        }
        let committed = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        assert_eq!(
            committed, generated,
            "schema/ever-flow-v1.json is stale: run the test with EVER_FLOW_BLESS=1"
        );
    }
}
