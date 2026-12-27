//! The validator: every save-time problem a document can have (plan §3).
//!
//! [`structure`] checks what the document and the registered kinds alone decide; [`validate`]
//! adds each kind's own check (a verb the target cannot do), which may read the workspace as the
//! saver through a [`CheckEnv`]. Every problem carries a stable `code`, the JSON pointer of the
//! part it is about, the step when there is one, and a sentence for a person.
//!
//! | Code | When |
//! |---|---|
//! | `schema` | an unknown field, a wrong type, a float, a key that is not printable ASCII, a bad duration, an input whose default is not of its type |
//! | `limits.size`, `limits.steps`, `limits.triggers`, `limits.edges`, `limits.inputs`, `limits.name`, `limits.description`, `limits.id`, `limits.retry`, `limits.timeout`, `limits.debounce` | over a limit of [`crate::doc`] |
//! | `entry.count` | not exactly one step without a step before it |
//! | `cycle` | an edge closes a loop (the edge's path); in `flows`, a `run_workflow` step that leads back to its own workflow |
//! | `unreachable` | a step no path from the first step reaches |
//! | `edge.unknown_step` | an edge names a step the document does not have |
//! | `edge.when` | `true`/`false` from a step that does not branch, or `success` from one that does |
//! | `edge.duplicate` | the same `(from, to, when)` twice |
//! | `kind.unknown` | no plugin registered the step kind ("needs plugin backups") |
//! | `trigger.unknown` | no plugin registered the trigger kind |
//! | `trigger.filter` | the filter breaks the kind's schema; a hold rule on a kind that cannot be held |
//! | `with.schema` | `with` breaks the kind's input schema (placeholders stand in for their declared kind) |
//! | `on.required`, `on.kind` | the kind acts on a target and the step names none, or another kind of target |
//! | `on.untrusted` | the target is filled from a webhook trigger's fields, which the hook's caller writes |
//! | `verb.unsupported` | the kind's own check: the target cannot do this (A-H61-9) |
//! | `placeholder.unresolved` | a malformed placeholder, or one nothing provides at that place |
//! | `secret.value` | a literal that looks like a secret value: use a reference (`${{ secrets.NAME }}`) |
//! | `host.undeclared` | an outbound address whose host is not in `settings.hosts` |
//! | `permission.missing` | the saver lacks a step's permission (A-H61-6) |

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ever_one_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalogue;
use crate::doc::{
    self, Document, InputType, MAX_BYTES, MAX_DEBOUNCE, MAX_DESCRIPTION_CHARS, MAX_EDGES,
    MAX_INPUTS, MAX_NAME_CHARS, MAX_RETRY_ATTEMPTS, MAX_STEPS, MAX_TIMEOUT, MAX_TRIGGERS, SCHEMA,
    When,
};
use crate::placeholder::{self, Namespace, Reference};
use crate::step::{CheckEnv, FlowSteps, StepDoc, StepKind, ValueKind, valid_id};
use crate::trigger::{FlowTriggers, TriggerKind, TriggerSource};

/// One thing wrong with a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// A stable code (the table in the module documentation).
    pub code: String,
    /// The JSON pointer of the part it is about (`""` for the whole document).
    pub path: String,
    /// The step it is about, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// What is wrong, for a person.
    pub message: String,
}

impl Problem {
    /// A problem.
    #[must_use]
    pub fn new(
        code: impl Into<String>,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            path: path.into(),
            step: None,
            message: message.into(),
        }
    }

    /// The problem, about `step`.
    #[must_use]
    pub fn at_step(mut self, step: impl Into<String>) -> Self {
        self.step = Some(step.into());
        self
    }
}

/// The JSON pointer of `tokens` (`~` and `/` escaped).
#[must_use]
pub fn pointer<S: AsRef<str>>(tokens: &[S]) -> String {
    let mut out = String::new();
    for token in tokens {
        out.push('/');
        out.push_str(&token.as_ref().replace('~', "~0").replace('/', "~1"));
    }
    out
}

/// The kinds a document is checked against.
pub trait KindsView: Send + Sync {
    /// The step kind `id`.
    fn step(&self, id: &str) -> Option<StepKind>;
    /// The trigger kind `id`.
    fn trigger(&self, id: &str) -> Option<TriggerKind>;
}

/// The registered kinds: both slots.
#[derive(Debug, Clone, Default)]
pub struct Kinds {
    /// The step kinds.
    pub steps: FlowSteps,
    /// The trigger kinds.
    pub triggers: FlowTriggers,
}

impl Kinds {
    /// The view over two slots.
    #[must_use]
    pub const fn new(steps: FlowSteps, triggers: FlowTriggers) -> Self {
        Self { steps, triggers }
    }
}

impl KindsView for Kinds {
    fn step(&self, id: &str) -> Option<StepKind> {
        self.steps.get(id)
    }

    fn trigger(&self, id: &str) -> Option<TriggerKind> {
        self.triggers.get(id)
    }
}

/// Who saves the document, and what a kind's check may read.
pub struct SaveContext<'a> {
    /// The workspace it is saved in.
    pub workspace: WorkspaceId,
    /// Whether the saver holds a permission (`backups:run`).
    pub may: &'a (dyn Fn(&str) -> bool + Send + Sync),
    /// What a kind's own check reads as the saver; without it, kind checks are skipped.
    pub env: Option<&'a dyn CheckEnv>,
}

impl std::fmt::Debug for SaveContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveContext")
            .field("workspace", &self.workspace)
            .field("env", &self.env.is_some())
            .finish_non_exhaustive()
    }
}

/// Every problem of `doc` (empty: it may be saved).
pub async fn validate(doc: &Document, kinds: &dyn KindsView, cx: &SaveContext<'_>) -> Vec<Problem> {
    let mut problems = structure(doc, kinds, cx.may);
    if let Some(env) = cx.env {
        for (id, step) in &doc.steps {
            if let Some(kind) = kinds.step(&step.kind) {
                let view = StepDoc {
                    id,
                    step,
                    settings: &doc.settings,
                };
                problems.extend(kind.check(env, &view).await);
            }
        }
    }
    problems.sort_by(|a, b| (&a.path, &a.code).cmp(&(&b.path, &b.code)));
    problems.dedup();
    problems
}

/// The problems the document and the registered kinds alone decide (no kind checks).
#[must_use]
pub fn structure(
    doc: &Document,
    kinds: &dyn KindsView,
    may: &dyn Fn(&str) -> bool,
) -> Vec<Problem> {
    let mut p = Vec::new();
    let value = doc.to_value();
    doc::scan(&value, "", 0, &mut p);
    if doc.schema != SCHEMA {
        p.push(Problem::new(
            "schema",
            "/schema",
            format!("`schema` is \"{SCHEMA}\""),
        ));
    }
    let size = doc::canonical_bytes(&value).len();
    if size > MAX_BYTES {
        p.push(Problem::new(
            "limits.size",
            "",
            format!("the document is {size} bytes; at most {MAX_BYTES} are allowed"),
        ));
    }
    limits(doc, &mut p);
    inputs(doc, &mut p);
    let graph = edges(doc, kinds, &mut p);
    step_kinds(doc, kinds, may, &mut p);
    trigger_kinds(doc, kinds, &mut p);
    placeholders(doc, kinds, &graph, &mut p);
    secrets(doc, kinds, &mut p);
    p
}

#[allow(
    clippy::too_many_lines,
    reason = "one block per limit, in the order of the table"
)]
fn limits(doc: &Document, p: &mut Vec<Problem>) {
    if doc.name.trim().is_empty() {
        p.push(Problem::new("schema", "/name", "a workflow has a name"));
    }
    if doc.name.chars().count() > MAX_NAME_CHARS {
        p.push(Problem::new(
            "limits.name",
            "/name",
            format!("a name has at most {MAX_NAME_CHARS} characters"),
        ));
    }
    if doc
        .description
        .as_ref()
        .is_some_and(|d| d.chars().count() > MAX_DESCRIPTION_CHARS)
    {
        p.push(Problem::new(
            "limits.description",
            "/description",
            format!("a description has at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    let counts = [
        (
            "limits.steps",
            "/steps",
            doc.steps.len(),
            MAX_STEPS,
            "steps",
        ),
        (
            "limits.triggers",
            "/triggers",
            doc.triggers.len(),
            MAX_TRIGGERS,
            "triggers",
        ),
        (
            "limits.edges",
            "/edges",
            doc.edges.len(),
            MAX_EDGES,
            "edges",
        ),
        (
            "limits.inputs",
            "/inputs",
            doc.inputs.len(),
            MAX_INPUTS,
            "inputs",
        ),
    ];
    for (code, path, count, max, what) in counts {
        if count > max {
            p.push(Problem::new(
                code,
                path,
                format!("{count} {what}; a workflow has at most {max}"),
            ));
        }
    }
    for id in doc.steps.keys() {
        if !valid_id(id) {
            p.push(
                Problem::new(
                    "limits.id",
                    pointer(&["steps", id]),
                    format!("`{id}` is not a step id: lower-case letters, digits and _, starting with a letter, at most 40"),
                )
                .at_step(id.clone()),
            );
        }
    }
    for name in doc.inputs.keys() {
        if !valid_id(name) {
            p.push(Problem::new(
                "limits.id",
                pointer(&["inputs", name]),
                format!("`{name}` is not an input name: lower-case letters, digits and _, starting with a letter, at most 40"),
            ));
        }
    }
    if doc
        .settings
        .timeout
        .is_some_and(|t| t.duration() > MAX_TIMEOUT)
    {
        p.push(Problem::new(
            "limits.timeout",
            "/settings/timeout",
            "a run's timeout is at most 7d",
        ));
    }
    for (index, trigger) in doc.triggers.iter().enumerate() {
        if trigger
            .debounce
            .is_some_and(|d| d.duration() > MAX_DEBOUNCE)
        {
            p.push(Problem::new(
                "limits.debounce",
                format!("/triggers/{index}/debounce"),
                "a debounce is at most 1d",
            ));
        }
    }
    for (index, host) in doc.settings.hosts.iter().enumerate() {
        if !valid_host(host) {
            p.push(Problem::new(
                "schema",
                format!("/settings/hosts/{index}"),
                format!(
                    "`{host}` is not a host name (lower case, no scheme; a port as `host:8443`)"
                ),
            ));
        }
    }
    for (id, step) in &doc.steps {
        if let Some(retry) = step.retry
            && !(1..=MAX_RETRY_ATTEMPTS).contains(&retry.attempts)
        {
            p.push(
                Problem::new(
                    "limits.retry",
                    pointer(&["steps", id, "retry", "attempts"]),
                    format!("attempts are 1 to {MAX_RETRY_ATTEMPTS}"),
                )
                .at_step(id.clone()),
            );
        }
        if step
            .retry
            .and_then(|r| r.backoff)
            .is_some_and(|b| b.duration() > MAX_TIMEOUT)
        {
            p.push(
                Problem::new(
                    "limits.retry",
                    pointer(&["steps", id, "retry", "backoff"]),
                    "a back-off is at most 7d",
                )
                .at_step(id.clone()),
            );
        }
    }
}

/// A `settings.hosts` entry: a lower-case host name, with a port when the workflow calls one
/// (`hooks.example.org:8443`).
fn valid_host(entry: &str) -> bool {
    let (host, port) = match entry.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (entry, None),
    };
    port.is_none_or(|p| !p.starts_with('0') && p.parse::<u16>().is_ok_and(|n| n > 0))
        && !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

fn inputs(doc: &Document, p: &mut Vec<Problem>) {
    for (name, input) in &doc.inputs {
        let at = |field: &str| pointer(&["inputs", name.as_str(), field]);
        match (input.kind, input.values.is_empty()) {
            (InputType::Enum, true) => {
                p.push(Problem::new(
                    "schema",
                    at("values"),
                    "an enum input lists its values",
                ));
            }
            (kind, false) if kind != InputType::Enum => {
                p.push(Problem::new(
                    "schema",
                    at("values"),
                    "only an enum input lists values",
                ));
            }
            _ => {}
        }
        if let Some(default) = &input.default {
            let fits = match input.kind {
                InputType::Number => default.is_i64() || default.is_u64(),
                InputType::Boolean => default.is_boolean(),
                InputType::Enum => default
                    .as_str()
                    .is_some_and(|v| input.values.iter().any(|x| x == v)),
                _ => default.is_string(),
            };
            if !fits {
                p.push(Problem::new(
                    "schema",
                    at("default"),
                    format!("the default is not a {} value", input.kind.as_str()),
                ));
            }
        }
    }
}

/// The step graph of the edges whose ends exist.
struct Graph {
    /// Out-neighbours by step.
    next: BTreeMap<String, BTreeSet<String>>,
    /// In-neighbours by step.
    prev: BTreeMap<String, BTreeSet<String>>,
}

impl Graph {
    /// Every step a path leads from to `step` (its ancestors).
    fn ancestors(&self, step: &str) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut queue: VecDeque<&str> = VecDeque::from([step]);
        while let Some(here) = queue.pop_front() {
            for before in self.prev.get(here).into_iter().flatten() {
                if seen.insert(before.clone()) {
                    queue.push_back(before);
                }
            }
        }
        seen
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "edges, then the graph's entry, cycles and reach"
)]
fn edges(doc: &Document, kinds: &dyn KindsView, p: &mut Vec<Problem>) -> Graph {
    let mut graph = Graph {
        next: doc
            .steps
            .keys()
            .map(|k| (k.clone(), BTreeSet::new()))
            .collect(),
        prev: doc
            .steps
            .keys()
            .map(|k| (k.clone(), BTreeSet::new()))
            .collect(),
    };
    let mut seen = BTreeSet::new();
    let mut indexed: Vec<(usize, &str, &str)> = Vec::new();
    for (index, edge) in doc.edges.iter().enumerate() {
        let at = |field: &str| format!("/edges/{index}{field}");
        let mut known = true;
        for (field, id) in [("/from", &edge.from), ("/to", &edge.to)] {
            if !doc.steps.contains_key(id) {
                known = false;
                p.push(Problem::new(
                    "edge.unknown_step",
                    at(field),
                    format!("there is no step `{id}`"),
                ));
            }
        }
        if !seen.insert((edge.from.as_str(), edge.to.as_str(), edge.when)) {
            p.push(Problem::new(
                "edge.duplicate",
                at(""),
                format!(
                    "{} → {} ({}) is written twice",
                    edge.from,
                    edge.to,
                    edge.when.as_str()
                ),
            ));
        }
        let branches = doc
            .steps
            .get(&edge.from)
            .and_then(|s| kinds.step(&s.kind))
            .map(|k| k.spec.branches);
        match (edge.when, branches) {
            (When::True | When::False, Some(false)) => p.push(
                Problem::new(
                    "edge.when",
                    at("/when"),
                    format!(
                        "`{}` comes only from a step that answers yes or no (an if)",
                        edge.when.as_str()
                    ),
                )
                .at_step(edge.from.clone()),
            ),
            (When::Success, Some(true)) => p.push(
                Problem::new(
                    "edge.when",
                    at("/when"),
                    "a step that answers yes or no continues on `true` or `false`",
                )
                .at_step(edge.from.clone()),
            ),
            _ => {}
        }
        if known {
            graph
                .next
                .entry(edge.from.clone())
                .or_default()
                .insert(edge.to.clone());
            graph
                .prev
                .entry(edge.to.clone())
                .or_default()
                .insert(edge.from.clone());
            indexed.push((index, edge.from.as_str(), edge.to.as_str()));
        }
    }
    if doc.steps.is_empty() {
        p.push(Problem::new(
            "entry.count",
            "/steps",
            "a workflow has at least one step",
        ));
        return graph;
    }
    let entries: Vec<&String> = graph
        .prev
        .iter()
        .filter(|(_, before)| before.is_empty())
        .map(|(id, _)| id)
        .collect();
    if entries.len() != 1 {
        let names: Vec<&str> = entries.iter().map(|s| s.as_str()).collect();
        p.push(Problem::new(
            "entry.count",
            "/steps",
            if entries.is_empty() {
                "every step has a step before it: exactly one step starts the workflow".to_owned()
            } else {
                format!(
                    "exactly one step starts the workflow; {} have no step before them",
                    names.join(", ")
                )
            },
        ));
    }
    // Cycles: an edge from a step to one of its ancestors (or to itself) closes a loop.
    let mut reported = BTreeSet::new();
    for (index, from, to) in &indexed {
        if (from == to || graph.ancestors(from).contains(*to)) && reported.insert(*index) {
            p.push(Problem::new(
                "cycle",
                format!("/edges/{index}"),
                format!("{from} → {to} closes a loop; a workflow runs each step at most once"),
            ));
        }
    }
    if let [entry] = entries.as_slice() {
        let mut reached = BTreeSet::from([(*entry).clone()]);
        let mut queue = VecDeque::from([(*entry).clone()]);
        while let Some(here) = queue.pop_front() {
            for after in graph.next.get(&here).into_iter().flatten() {
                if reached.insert(after.clone()) {
                    queue.push_back(after.clone());
                }
            }
        }
        for id in doc.steps.keys() {
            if !reached.contains(id) {
                p.push(
                    Problem::new(
                        "unreachable",
                        pointer(&["steps", id]),
                        format!("no path from {entry} reaches {id}"),
                    )
                    .at_step(id.clone()),
                );
            }
        }
    }
    graph
}

fn unknown_message(what: &str, id: &str, planned: Option<catalogue::Planned>) -> String {
    match planned {
        Some(planned) => format!(
            "needs plugin {} (the {what} kind `{id}`, spec {})",
            planned.owner, planned.spec
        ),
        None => format!("no plugin provides the {what} kind `{id}`"),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one block per step check, in the order of the table"
)]
fn step_kinds(
    doc: &Document,
    kinds: &dyn KindsView,
    may: &dyn Fn(&str) -> bool,
    p: &mut Vec<Problem>,
) {
    // A webhook's field passed on through an output that gives back what its step was given is
    // still the caller's.
    let carried = crate::carry::Carried::of(doc, &|kind| kinds.step(kind).map(|k| k.spec));
    for (id, step) in &doc.steps {
        let at = |field: &str| format!("{}{field}", pointer(&["steps", id]));
        let Some(kind) = kinds.step(&step.kind) else {
            p.push(
                Problem::new(
                    "kind.unknown",
                    at("/kind"),
                    unknown_message("step", &step.kind, catalogue::step(&step.kind)),
                )
                .at_step(id.clone()),
            );
            continue;
        };
        let spec = &kind.spec;
        match (spec.on.target(), &step.on) {
            (None, Some(_)) => p.push(
                Problem::new(
                    "on.kind",
                    at("/on"),
                    format!("{} acts on nothing; remove `on`", spec.title),
                )
                .at_step(id.clone()),
            ),
            (Some(target), None) => p.push(
                Problem::new(
                    "on.required",
                    at("/on"),
                    format!("{} acts on a {target}: name it in `on`", spec.title),
                )
                .at_step(id.clone()),
            ),
            (Some(target), Some(on)) if on.kind() != target => p.push(
                Problem::new(
                    "on.kind",
                    at("/on"),
                    format!("{} acts on a {target}, not a {}", spec.title, on.kind()),
                )
                .at_step(id.clone()),
            ),
            _ => {}
        }
        if let Some(on) = &step.on
            && let Some(reference) = placeholder::whole(on.id())
            && reference.namespace == Namespace::Inputs
            && let Some(input) = doc.inputs.get(&reference.path[0])
            && matches!(
                input.kind,
                InputType::Resource | InputType::Node | InputType::Environment | InputType::Project
            )
            && input.kind.as_str() != on.kind()
        {
            p.push(
                Problem::new(
                    "on.kind",
                    at("/on"),
                    format!(
                        "input `{}` is a {}, not a {}",
                        reference.path[0],
                        input.kind.as_str(),
                        on.kind()
                    ),
                )
                .at_step(id.clone()),
            );
        }
        // A step acts with the saver's rights: what it acts on is never chosen by whoever calls a
        // webhook. An event's fields name what the event is about.
        if let Some(on) = &step.on
            && carried
                .reads(on.id())
                .iter()
                .any(|(namespace, _)| *namespace == Namespace::Trigger)
            && doc.triggers.iter().any(|t| {
                kinds
                    .trigger(&t.kind)
                    .is_some_and(|k| k.spec.source == TriggerSource::Webhook)
            })
        {
            p.push(
                Problem::new(
                    "on.untrusted",
                    at("/on"),
                    format!(
                        "{} would act on what a webhook's caller sends: name its target, or take it from an input",
                        spec.title
                    ),
                )
                .at_step(id.clone()),
            );
        }
        if step
            .timeout
            .is_some_and(|t| t.duration() > spec.max_timeout)
        {
            p.push(
                Problem::new(
                    "limits.timeout",
                    at("/timeout"),
                    format!(
                        "{} takes at most {} seconds",
                        spec.title,
                        spec.max_timeout.as_secs()
                    ),
                )
                .at_step(id.clone()),
            );
        }
        if !spec.permission.is_empty() && !may(spec.permission) {
            p.push(
                Problem::new(
                    "permission.missing",
                    at(""),
                    format!(
                        "saving a {} step needs `{}`, which your role does not include; the workflow would run with your rights",
                        spec.title, spec.permission
                    ),
                )
                .at_step(id.clone()),
            );
        }
        let schema = (spec.inputs)();
        let with = Value::Object(step.with.clone());
        let mut kind_problems = Vec::new();
        let stood_in = stand_in(
            &with,
            Some(&schema),
            &at("/with"),
            doc,
            kinds,
            &mut kind_problems,
        );
        for message in kind_problems {
            p.push(Problem::new("with.schema", message.0, message.1).at_step(id.clone()));
        }
        if let Err(why) = ever_one_plugin_api::schema::validate(&schema, &stood_in) {
            p.push(Problem::new("with.schema", at("/with"), why).at_step(id.clone()));
        }
        for lasts_at in spec.lasts {
            let Some(lasts) = with
                .pointer(lasts_at)
                .and_then(Value::as_str)
                .and_then(crate::doc::parse_duration)
            else {
                continue;
            };
            let longest = spec.max_timeout.min(doc.settings.deadline());
            if lasts > longest {
                p.push(
                    Problem::new(
                        "limits.timeout",
                        format!("{}{lasts_at}", at("/with")),
                        format!(
                            "{} lasts at most {} seconds here (its kind's longest, and the run's `settings.timeout`)",
                            spec.title,
                            longest.as_secs()
                        ),
                    )
                    .at_step(id.clone()),
                );
            } else if step.timeout.is_some_and(|t| t.duration() < lasts) {
                p.push(
                    Problem::new(
                        "limits.timeout",
                        at("/timeout"),
                        format!(
                            "the timeout is shorter than the {} seconds this step lasts; give it longer or leave it out",
                            lasts.as_secs()
                        ),
                    )
                    .at_step(id.clone()),
                );
            }
        }
        for host_at in spec.hosts {
            let Some(address) = with.pointer(host_at) else {
                continue;
            };
            let path = format!("{}{host_at}", at("/with"));
            match address.as_str().map(host_of) {
                Some(Ok(reach))
                    if doc
                        .settings
                        .hosts
                        .iter()
                        .any(|entry| reach.allowed_by(entry)) => {}
                Some(Ok(reach)) => p.push(
                    Problem::new(
                        "host.undeclared",
                        path,
                        format!(
                            "`{}` is not in settings.hosts; add it to let this workflow call it",
                            reach.shown()
                        ),
                    )
                    .at_step(id.clone()),
                ),
                _ => p.push(
                    Problem::new(
                        "host.undeclared",
                        path,
                        "write the address's scheme and host out, with no user part, placeholder or backslash before its path (a placeholder may fill the path)",
                    )
                    .at_step(id.clone()),
                ),
            }
        }
    }
}

/// Where an outbound address goes: its host (lower case) and its port (its scheme's when it names
/// none).
struct Reach {
    host: String,
    port: u16,
    /// The port is its scheme's own (`https://h/`, `https://h:443/`).
    own_port: bool,
}

impl Reach {
    /// As a problem names it: the host, with the port when it is not the scheme's own.
    fn shown(&self) -> String {
        if self.own_port {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// A `settings.hosts` entry allows it: the same host, at the port the entry names or, when it
    /// names none, at the scheme's own port. `hooks.example.org` and `hooks.example.org:443` both
    /// allow `https://hooks.example.org/x`; only `hooks.example.org:8443` allows `…:8443`.
    fn allowed_by(&self, entry: &str) -> bool {
        match entry.rsplit_once(':') {
            Some((host, port)) => {
                host == self.host && port.parse::<u16>().is_ok_and(|p| p == self.port)
            }
            None => entry == self.host && self.own_port,
        }
    }
}

/// Where an absolute `http` or `https` address goes (`https://Hooks.example.org:8443/x` →
/// `hooks.example.org` at 8443, `https://hooks.example.org/x` → `hooks.example.org` at its
/// scheme's 443). Everything before the path (the scheme and the authority, up to the first `/`,
/// `?` or `#` after `://`) must be literal: no placeholder, no variable syntax, no `\` (which URL
/// readers take for `/`) and no user part (`@`), so no value filled in at run time can move the
/// host. That prefix is read with the `url` crate; an error otherwise.
fn host_of(address: &str) -> Result<Reach, ()> {
    let address = address.trim();
    let (scheme, rest) = address.split_once("://").ok_or(())?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let prefix = &address[..scheme.len() + 3 + end];
    if prefix.contains(['{', '}', '$', '\\', '@']) || prefix.chars().any(char::is_whitespace) {
        return Err(());
    }
    let parsed = url::Url::parse(prefix).map_err(|_| ())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(());
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .map(str::to_ascii_lowercase)
        .ok_or(())?;
    Ok(Reach {
        host,
        port: parsed.port_or_known_default().ok_or(())?,
        own_port: parsed.port().is_none(),
    })
}

fn trigger_kinds(doc: &Document, kinds: &dyn KindsView, p: &mut Vec<Problem>) {
    for (index, trigger) in doc.triggers.iter().enumerate() {
        let at = |field: &str| format!("/triggers/{index}{field}");
        let Some(kind) = kinds.trigger(&trigger.kind) else {
            p.push(Problem::new(
                "trigger.unknown",
                at("/kind"),
                unknown_message("trigger", &trigger.kind, catalogue::trigger(&trigger.kind)),
            ));
            continue;
        };
        let schema = (kind.spec.filter)();
        let filter = Value::Object(trigger.filter.clone());
        let mut kind_problems = Vec::new();
        let stood_in = stand_in(
            &filter,
            Some(&schema),
            &at("/filter"),
            doc,
            kinds,
            &mut kind_problems,
        );
        for (path, message) in kind_problems {
            p.push(Problem::new("trigger.filter", path, message));
        }
        if let Err(why) = ever_one_plugin_api::schema::validate(&schema, &stood_in) {
            p.push(Problem::new("trigger.filter", at("/filter"), why));
        }
        if trigger.hold.is_some() && !kind.spec.holdable {
            p.push(Problem::new(
                "trigger.filter",
                at("/hold"),
                format!("{} cannot be held; remove `hold`", kind.spec.title),
            ));
        }
    }
}

/// `value` with every whole-placeholder string replaced by a value its schema accepts (so a
/// placeholder passes the kind's schema), recording where a placeholder's declared kind cannot
/// fit the schema's type.
fn stand_in(
    value: &Value,
    schema: Option<&Value>,
    path: &str,
    doc: &Document,
    kinds: &dyn KindsView,
    mismatches: &mut Vec<(String, String)>,
) -> Value {
    match value {
        Value::String(text) => {
            if let Some(reference) = placeholder::whole(text) {
                if let (Some(declared), Some(types)) = (
                    declared_kind(&reference, doc, kinds),
                    schema.and_then(schema_types),
                ) && !types.iter().any(|t| kind_fits(declared, t))
                {
                    mismatches.push((
                        path.to_owned(),
                        format!(
                            "{} is {}; this field takes {}",
                            reference.text(),
                            declared.as_str(),
                            types.join(" or ")
                        ),
                    ));
                }
                return standin(schema);
            }
            if placeholder::has_placeholders(text) {
                // Text with placeholders inside stays text; its pieces are checked elsewhere.
                return Value::String(placeholder::literal_parts(text).replace(' ', "x"));
            }
            value.clone()
        }
        Value::Array(items) => {
            let sub = schema.and_then(|s| s.get("items"));
            Value::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        stand_in(item, sub, &format!("{path}/{i}"), doc, kinds, mismatches)
                    })
                    .collect(),
            )
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                let sub = schema.and_then(|s| {
                    s.get("properties")
                        .and_then(|props| props.get(key))
                        .or_else(|| s.get("additionalProperties").filter(|a| a.is_object()))
                });
                let here = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                out.insert(
                    key.clone(),
                    stand_in(item, sub, &here, doc, kinds, mismatches),
                );
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn schema_types(schema: &Value) -> Option<Vec<&str>> {
    match schema.get("type")? {
        Value::String(t) => Some(vec![t.as_str()]),
        Value::Array(list) => Some(list.iter().filter_map(Value::as_str).collect()),
        _ => None,
    }
}

fn kind_fits(kind: ValueKind, schema_type: &str) -> bool {
    match kind {
        ValueKind::Any => true,
        ValueKind::String => schema_type == "string",
        ValueKind::Number => schema_type == "integer" || schema_type == "number",
        ValueKind::Boolean => schema_type == "boolean",
        ValueKind::Object => schema_type == "object",
        ValueKind::Array => schema_type == "array",
    }
}

/// A value the (sub)schema accepts, as far as one can be made from it.
fn standin(schema: Option<&Value>) -> Value {
    let Some(schema) = schema.and_then(Value::as_object) else {
        return Value::String("x".into());
    };
    if let Some(first) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|e| e.first())
    {
        return first.clone();
    }
    if let Some(constant) = schema.get("const") {
        return constant.clone();
    }
    let ty = match schema.get("type") {
        Some(Value::String(t)) => t.as_str(),
        Some(Value::Array(list)) => list.first().and_then(Value::as_str).unwrap_or("string"),
        _ => "string",
    };
    match ty {
        "integer" | "number" => schema
            .get("minimum")
            .and_then(Value::as_i64)
            .map_or_else(|| Value::from(0), Value::from),
        "boolean" => Value::Bool(false),
        "array" => Value::Array(Vec::new()),
        "object" => Value::Object(Map::new()),
        "null" => Value::Null,
        _ => match schema.get("format").and_then(Value::as_str) {
            Some("uri") => Value::String("https://example.org/".into()),
            Some("email") => Value::String("a@example.org".into()),
            _ => {
                let min = schema
                    .get("minLength")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(1)
                    .clamp(1, 64);
                Value::String("x".repeat(min))
            }
        },
    }
}

/// The kind a placeholder's value is declared as, when the document or a kind says.
fn declared_kind(
    reference: &Reference,
    doc: &Document,
    kinds: &dyn KindsView,
) -> Option<ValueKind> {
    let first = reference.path.first()?;
    match reference.namespace {
        Namespace::Inputs => {
            if reference.path.len() > 1 {
                return None;
            }
            doc.inputs.get(first).map(|input| match input.kind {
                InputType::Number => ValueKind::Number,
                InputType::Boolean => ValueKind::Boolean,
                _ => ValueKind::String,
            })
        }
        Namespace::Workspace => Some(ValueKind::String),
        Namespace::Steps => {
            if reference.path.len() > 2 {
                return None;
            }
            let step = doc.steps.get(first)?;
            kinds
                .step(&step.kind)?
                .spec
                .output(reference.path.get(1)?)
                .map(|o| o.kind)
        }
        Namespace::Trigger => {
            if reference.path.len() > 1 {
                return None;
            }
            let mut found: Option<ValueKind> = None;
            for trigger in &doc.triggers {
                let field = kinds.trigger(&trigger.kind)?.spec.field(first)?;
                if found.is_some_and(|k| k != field.kind) {
                    return Some(ValueKind::Any);
                }
                found = Some(field.kind);
            }
            found
        }
    }
}

/// Where a placeholder is written: in a step (which may read earlier steps), a trigger filter
/// (inputs and the workspace only) or an input's default (none at all).
#[derive(Clone, Copy)]
enum Place<'a> {
    Step(&'a str),
    Filter,
    Default,
}

/// What decides whether a placeholder resolves where it is written.
struct RefCheck<'a> {
    doc: &'a Document,
    kinds: &'a dyn KindsView,
    graph: &'a Graph,
    /// Every trigger kind of the document is registered (else trigger fields are not judged).
    all_known: bool,
    /// The fields every trigger of the document gives.
    fields: BTreeSet<&'static str>,
}

impl RefCheck<'_> {
    fn why(&self, reference: &Reference, place: Place<'_>) -> Option<String> {
        let first = reference.path[0].as_str();
        match (reference.namespace, place) {
            (_, Place::Default) => Some("an input's default is a plain value".to_owned()),
            (Namespace::Trigger | Namespace::Steps, Place::Filter) => {
                Some("a trigger's filter reads only inputs and the workspace".to_owned())
            }
            (Namespace::Workspace, _) => (reference.path.len() != 1
                || !matches!(first, "id" | "name"))
            .then(|| "the workspace gives `workspace.id` and `workspace.name`".to_owned()),
            (Namespace::Inputs, _) => (!self.doc.inputs.contains_key(first))
                .then(|| format!("the workflow has no input `{first}`")),
            (Namespace::Trigger, Place::Step(_)) => {
                if !self.all_known || self.fields.contains(first) {
                    return None;
                }
                Some(if self.doc.triggers.is_empty() {
                    "the workflow has no trigger".to_owned()
                } else {
                    format!("not every trigger of this workflow gives `{first}`")
                })
            }
            (Namespace::Steps, Place::Step(here)) => {
                let Some(source) = self.doc.steps.get(first) else {
                    return Some(format!("there is no step `{first}`"));
                };
                if !self.graph.ancestors(here).contains(first) {
                    return Some(format!("`{first}` does not always run before `{here}`"));
                }
                let output = reference.path[1].as_str();
                match self.kinds.step(&source.kind) {
                    Some(kind) if kind.spec.output(output).is_none() => {
                        Some(format!("{} gives no output `{output}`", kind.spec.title))
                    }
                    _ => None,
                }
            }
        }
    }

    fn visit(&self, value: &Value, path: &str, place: Place<'_>, p: &mut Vec<Problem>) {
        let step = match place {
            Place::Step(id) => Some(id.to_owned()),
            _ => None,
        };
        placeholder::walk_strings(value, path, &mut |at, text| {
            let message = match placeholder::references(text) {
                Err(malformed) => Some(malformed.reason),
                Ok(found) => found
                    .iter()
                    .find_map(|r| self.why(r, place).map(|why| format!("{}: {why}", r.text()))),
            };
            if let Some(message) = message {
                let mut problem = Problem::new("placeholder.unresolved", at, message);
                problem.step.clone_from(&step);
                p.push(problem);
            }
        });
    }
}

fn placeholders(doc: &Document, kinds: &dyn KindsView, graph: &Graph, p: &mut Vec<Problem>) {
    let all_known = doc
        .triggers
        .iter()
        .all(|t| kinds.trigger(&t.kind).is_some());
    let mut fields: Option<BTreeSet<&'static str>> = None;
    for trigger in &doc.triggers {
        if let Some(kind) = kinds.trigger(&trigger.kind) {
            let these: BTreeSet<&'static str> = kind.spec.fields.iter().map(|f| f.name).collect();
            fields = Some(match fields {
                None => these,
                Some(before) => before.intersection(&these).copied().collect(),
            });
        }
    }
    let check = RefCheck {
        doc,
        kinds,
        graph,
        all_known,
        fields: fields.unwrap_or_default(),
    };
    for (id, step) in &doc.steps {
        let base = pointer(&["steps", id.as_str()]);
        check.visit(
            &Value::Object(step.with.clone()),
            &format!("{base}/with"),
            Place::Step(id),
            p,
        );
        if let Some(on) = &step.on {
            check.visit(
                &Value::String(on.id().to_owned()),
                &format!("{base}/on/{}", on.kind()),
                Place::Step(id),
                p,
            );
        }
    }
    for (index, trigger) in doc.triggers.iter().enumerate() {
        check.visit(
            &Value::Object(trigger.filter.clone()),
            &format!("/triggers/{index}/filter"),
            Place::Filter,
            p,
        );
    }
    for (name, input) in &doc.inputs {
        if let Some(default) = &input.default {
            check.visit(
                default,
                &format!("{}/default", pointer(&["inputs", name.as_str()])),
                Place::Default,
                p,
            );
        }
    }
}

/// `commits`: the full JSON pointers of the fields that hold a commit id.
fn secret_check(
    value: &Value,
    path: &str,
    step: Option<&str>,
    commits: &[String],
    p: &mut Vec<Problem>,
) {
    placeholder::walk_strings(value, path, &mut |at, text| {
        let literal = placeholder::literal_parts(text);
        let commit = commits.iter().any(|c| c == at);
        if let Some(why) = literal
            .split_whitespace()
            .find_map(|token| looks_secret(token, commit))
        {
            let mut problem = Problem::new(
                "secret.value",
                at,
                format!(
                    "this looks like a secret value ({why}); keep it as a secret and write a reference: ${{{{ secrets.NAME }}}}"
                ),
            );
            problem.step = step.map(str::to_owned);
            p.push(problem);
        }
    });
}

fn secrets(doc: &Document, kinds: &dyn KindsView, p: &mut Vec<Problem>) {
    for (id, step) in &doc.steps {
        let base = format!("{}/with", pointer(&["steps", id.as_str()]));
        // Only the fields the step kind's spec marks hold a full commit id: never a key named
        // like one inside a free-form map (headers, a body), and nothing in a trigger's filter or
        // an input's default.
        let commits: Vec<String> = kinds
            .step(&step.kind)
            .map(|kind| {
                kind.spec
                    .commits
                    .iter()
                    .map(|at| format!("{base}{at}"))
                    .collect()
            })
            .unwrap_or_default();
        secret_check(
            &Value::Object(step.with.clone()),
            &base,
            Some(id),
            &commits,
            p,
        );
    }
    for (index, trigger) in doc.triggers.iter().enumerate() {
        secret_check(
            &Value::Object(trigger.filter.clone()),
            &format!("/triggers/{index}/filter"),
            None,
            &[],
            p,
        );
    }
    for (name, input) in &doc.inputs {
        if let Some(default) = &input.default {
            secret_check(
                default,
                &format!("{}/default", pointer(&["inputs", name.as_str()])),
                None,
                &[],
                p,
            );
        }
    }
}

/// H09's "looks like a secret" for one token, except identifiers a workflow writes all the time:
/// commit ids and the platform's own ids (`res_01J…`, `tgt_01j…`, a bare ULID).
fn looks_secret(token: &str, commit_field: bool) -> Option<&'static str> {
    // An abbreviated commit id (7 to 12 hexadecimal characters) anywhere; a full one (40, or 64
    // for SHA-256) only in a field the step kind marks as a commit. Elsewhere a long hexadecimal
    // string may be a key: 16 or 32 random bytes written in hexadecimal are 32 or 64 characters.
    let is_hex = token.bytes().all(|b| b.is_ascii_hexdigit())
        && (matches!(token.len(), 7..=12)
            || (commit_field && (matches!(token.len(), 7..=40) || token.len() == 64)));
    // A ULID: 26 Crockford base 32 characters, all in upper case or all in lower case, the first 0
    // to 7: 26 characters of base 32 hold 130 bits, a ULID 128.
    let is_ulid = |s: &str, upper: bool| {
        s.len() == 26
            && s.starts_with(|c: char| ('0'..='7').contains(&c))
            && s.bytes().all(|b| {
                b.is_ascii_digit()
                    || if upper {
                        b.is_ascii_uppercase() && !matches!(b, b'I' | b'L' | b'O' | b'U')
                    } else {
                        b.is_ascii_lowercase() && !matches!(b, b'i' | b'l' | b'o' | b'u')
                    }
            })
    };
    // The platform writes its ids in two ways: `<prefix>_` and the ULID in upper case, as the
    // resource model does (`res_01J…`), or in lower case, as most plugins do (`tgt_01j…`: the
    // places `discovery.sources` lists, which a discovery trigger's `place` names).
    let id_prefix = token
        .split_once('_')
        .filter(|(prefix, rest)| {
            (1..=8).contains(&prefix.len())
                && prefix.bytes().all(|b| b.is_ascii_lowercase())
                && (is_ulid(rest, true) || is_ulid(rest, false))
        })
        .map(|(prefix, _)| prefix);
    // A credential's prefix (`whsec_`, the platform's own `osrv_`) before an id's shape makes a
    // credential, not an id: checked before any exemption.
    if let Some(prefix) = id_prefix
        && token
            .get(..=prefix.len())
            .is_some_and(ever_one_secrets_api::looks::credential_prefix)
    {
        return Some("a credential prefix");
    }
    if is_hex || is_ulid(token, true) || id_prefix.is_some() {
        return None;
    }
    ever_one_secrets_api::looks::secret_value(token)
}

#[cfg(test)]
mod tests;
