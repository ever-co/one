//! Step kinds: what a step can be, how it runs, and the [`FlowSteps`] slot.
//!
//! A step kind is **registered by the plugin that owns the capability** (spec 082 decision 1):
//! `deployments` registers `deploy` and `rollback`, `backups` registers `backup` and `restore`. A
//! registration is a [`StepKindSpec`] (what an editor and an agent need to write the step, and
//! what the engine needs to run it safely) and a [`Runner`]:
//!
//! - [`Runner::Action`]: the step calls one action of the owner through the action layer, as the
//!   workflow ([`StepEnv::invoke`]), with the step's idempotency key as `request_key`; when the
//!   action starts a durable program, the step follows that program to its end
//!   ([`Follow::Program`]) and cancels it by signalling `cancel`. A step whose start's answer was
//!   lost (its transaction rolled back after the action ran) can find that program again only
//!   when the action starts it for the step's key with `ever_one_programs::Starter::start_keyed`
//!   and the kind says so ([`Follow::ProgramByKey`]); otherwise its lost work cannot be told
//!   ([`Lookup::Unknown`]) and the run says that work may still run;
//! - [`Runner::Code`]: the kind's own [`StepRun`] (`start`, `poll`, `cancel`), for kinds that are
//!   not one action.
//!
//! **Rules every kind follows** (checked by the conformance kit in `testing`): `start` (and an
//! action runner's action) is idempotent by [`StepInput::key`], so the same key twice makes one
//! effect; `cancel` of a finished handle succeeds; a `cancellable` kind stops the work it started;
//! the outputs are the declared ones, of the declared kinds.
//!
//! A kind never sees the database: everything it may do goes through [`StepEnv`] at run time and
//! [`CheckEnv`] when a document is saved.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::doc::{Settings, Step, Target};
use crate::validate::Problem;

/// The longest step id, input name or step kind id, in characters.
pub const MAX_ID_CHARS: usize = 40;

/// How long a program-following step waits between two looks at its program.
pub const PROGRAM_POLL: Duration = Duration::from_secs(2);

/// How far past the length a text is cut to ([`StepEnv::log_cut`]) a step reads it, so that a
/// secret value starting before the cut is in the text whole and hidden whole (spec 082 / H61): the
/// longest form the redactor hides of the longest value a variable may hold, its URL-encoded form,
/// three bytes for each of [`ever_one_secrets_api::MAX_VALUE_BYTES`]. That length is the least a
/// backend must accept, not a cap on what one holds: the platform's own backend and the secrets
/// plugin refuse a longer value as it is written, but a value another manager holds is read as it
/// is. So a value longer than that (or a credential shape longer than the margin) that starts
/// before the cut and runs past what was read is not covered: the text holds only its head, which
/// matches no pattern. A value made of text and secrets (a variable that references one, a plain
/// file with `render: true`) may hold up to 1 MiB, but what of it is secret is not that long: an
/// environment hides each secret it holds on its own too, and in the base64 of the value holding it
/// wherever it sits (flows does).
pub const CUT_MARGIN: usize = 3 * ever_one_secrets_api::MAX_VALUE_BYTES;

/// `text` cut to at most `max` bytes, on a character boundary.
#[must_use]
pub fn cut(text: &str, max: usize) -> &str {
    text.get(..text.floor_char_boundary(max)).unwrap_or(text)
}

/// Whether `id` is a valid step id, input name or step kind id: `[a-z][a-z0-9_]{0,39}`.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && id.len() <= MAX_ID_CHARS
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The kind of a declared value (an output, a trigger field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueKind {
    /// Text.
    String,
    /// An integer.
    Number,
    /// Yes or no.
    Boolean,
    /// An object.
    Object,
    /// A list.
    Array,
    /// Anything.
    Any,
}

impl ValueKind {
    /// The id on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Object => "object",
            Self::Array => "array",
            Self::Any => "any",
        }
    }

    /// Whether `value` is of this kind (`null` is of no kind but [`ValueKind::Any`]).
    #[must_use]
    pub const fn accepts(self, value: &Value) -> bool {
        matches!(
            (self, value),
            (Self::Any, _)
                | (Self::String, Value::String(_))
                | (Self::Number, Value::Number(_))
                | (Self::Boolean, Value::Bool(_))
                | (Self::Object, Value::Object(_))
                | (Self::Array, Value::Array(_))
        )
    }
}

/// A value a kind declares: a step's output, a trigger's field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Output {
    /// Its name (`address`).
    pub name: &'static str,
    /// Its kind.
    pub kind: ValueKind,
    /// What it is, in one sentence.
    pub description: &'static str,
}

/// What a step of a kind acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnRule {
    /// Nothing: a step of this kind has no `on`.
    None,
    /// A resource, of one of these resource kinds (empty: any kind).
    Resource(&'static [&'static str]),
    /// A node.
    Node,
    /// An environment.
    Environment,
    /// A project.
    Project,
}

impl OnRule {
    /// The target kind a step must name (`resource`, `node`, …), or `None`.
    #[must_use]
    pub const fn target(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Resource(_) => Some("resource"),
            Self::Node => Some("node"),
            Self::Environment => Some("environment"),
            Self::Project => Some("project"),
        }
    }
}

fn any_object() -> Value {
    serde_json::json!({ "type": "object" })
}

/// One step kind: what an editor, an agent and the engine need to know about it.
#[derive(Debug, Clone, Copy)]
pub struct StepKindSpec {
    /// The id documents write (`deploy`, `run_command`): `[a-z][a-z0-9_]{0,39}`.
    pub id: &'static str,
    /// The plugin that registers it (shown as "needs plugin …" when it is off).
    pub owner: &'static str,
    /// What a person calls it ("Deploy").
    pub title: &'static str,
    /// The list editor's line, with `{on}` and `{with.<field>}` slots ("Deploy {on} at
    /// {with.commit}").
    pub sentence: &'static str,
    /// The JSON Schema of `with`.
    pub inputs: fn() -> Value,
    /// What a finished step of this kind gives later steps (`{{steps.<id>.<output>}}`).
    pub outputs: &'static [Output],
    /// What it acts on.
    pub on: OnRule,
    /// The permission a person needs to save a workflow with this step (the run acts with the
    /// saver's rights). Empty: none beyond `flows:write`.
    pub permission: &'static str,
    /// How an effect of this kind is undone, in words (`rollback`), when it can be.
    pub undo: Option<&'static str>,
    /// Cancelling the step stops the work it started.
    pub cancellable: bool,
    /// How long a step may take by default.
    pub timeout: Duration,
    /// The longest `timeout` a step may ask for.
    pub max_timeout: Duration,
    /// A stand-in (a fake, a fallback until the owning spec lands): a registration without this
    /// flag replaces it.
    pub fallback: bool,
    /// The kind answers yes or no (an `if`): its edges are `true` and `false`, never `success`.
    pub branches: bool,
    /// JSON pointers into `with` whose value is an address the step calls: its host must be in
    /// the document's `settings.hosts`.
    pub hosts: &'static [&'static str],
    /// JSON pointers into `with` whose duration (`for: "2h"`) the step lasts at least: its default
    /// timeout grows to that and a minute more, and a `timeout` shorter than it is refused.
    pub lasts: &'static [&'static str],
    /// JSON pointers into `with` whose value is a commit id: a full one (40 hexadecimal
    /// characters, or 64) is not taken for a secret there. Anywhere else only an abbreviated one
    /// (7 to 12) is, whatever a key is named.
    pub commits: &'static [&'static str],
    /// JSON pointers into `with` whose value the step only shows people or hands on as it is (a
    /// notification's title and body, a child run's inputs): never what it acts on, whom it
    /// reaches, where it calls or what it links to. What a trigger fills may reach them in a child
    /// run, which nobody chose; every other parameter of a kind that needs a permission, and any of
    /// [`Self::hosts`], stays out of its reach. Empty (the default): every parameter.
    pub data: &'static [&'static str],
    /// The outputs that may give back what the step was given (an echo of its `with` or its
    /// target): `{{steps.<id>.<output>}}` of one of them reads, for who chose it, whatever the
    /// step's own `with` and `on` read, so a trigger's value passed on through it stays chosen by
    /// nobody (spec 082 / H61). Every other output is the kind's own: computed, never what it was
    /// given. Empty (the default): none.
    pub carries: &'static [&'static str],
}

/// What a step that lasts a while gets on top of it before it times out.
const LASTS_MARGIN: Duration = Duration::from_mins(1);

impl StepKindSpec {
    /// A spec with the defaults: no target, any object as `with`, no outputs, no permission,
    /// 10 minutes (at most 24 hours), not cancellable, not a fallback.
    #[must_use]
    pub const fn new(id: &'static str, owner: &'static str, title: &'static str) -> Self {
        Self {
            id,
            owner,
            title,
            sentence: title,
            inputs: any_object,
            outputs: &[],
            on: OnRule::None,
            permission: "",
            undo: None,
            cancellable: false,
            timeout: Duration::from_mins(10),
            max_timeout: Duration::from_hours(24),
            fallback: false,
            branches: false,
            hosts: &[],
            lasts: &[],
            commits: &[],
            data: &[],
            carries: &[],
        }
    }

    /// Whether the value at `at` (a JSON pointer into `with`) is only data ([`Self::data`]): at or
    /// below one of its pointers, and at or below none of [`Self::hosts`].
    #[must_use]
    pub fn is_data(&self, at: &str) -> bool {
        let under = |pointer: &&str| {
            at.strip_prefix(*pointer)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        self.data.iter().any(under) && !self.hosts.iter().any(under)
    }

    /// The longest duration `with` names at [`Self::lasts`], when one reads.
    #[must_use]
    pub fn lasted(&self, with: &Value) -> Option<Duration> {
        self.lasts
            .iter()
            .filter_map(|at| with.pointer(at).and_then(Value::as_str))
            .filter_map(crate::doc::parse_duration)
            .max()
    }

    /// How long a step of this kind may take: its own `timeout`, else the kind's default raised
    /// to what its `with` says it lasts (and a minute more), never past [`Self::max_timeout`].
    #[must_use]
    pub fn timeout_for(&self, timeout: Option<Duration>, with: &Value) -> Duration {
        timeout.unwrap_or_else(|| {
            let lasts = self
                .lasted(with)
                .map_or(Duration::ZERO, |d| d.saturating_add(LASTS_MARGIN));
            self.timeout.max(lasts).min(self.max_timeout)
        })
    }

    /// The declared output `name`.
    #[must_use]
    pub fn output(&self, name: &str) -> Option<Output> {
        self.outputs.iter().find(|o| o.name == name).copied()
    }

    /// What `flows.kinds` lists about it.
    #[must_use]
    pub fn describe(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "owner": self.owner,
            "title": self.title,
            "sentence": self.sentence,
            "inputs": (self.inputs)(),
            "outputs": self.outputs,
            "on": self.on.target(),
            "on_kinds": match self.on { OnRule::Resource(kinds) => kinds, _ => &[] },
            "permission": self.permission,
            "undo": self.undo,
            "cancellable": self.cancellable,
            "timeout_s": self.timeout.as_secs(),
            "max_timeout_s": self.max_timeout.as_secs(),
            "fallback": self.fallback,
            "branches": self.branches,
            "data": self.data,
            "carries": self.carries,
        })
    }
}

/// How an action runner finds the step's result, and whether a step whose answer was lost can
/// find its work again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follow {
    /// The action's answer is the result. Its work commits in the action's own transaction, so a
    /// step whose transaction was lost after the call cannot tell whether it was done
    /// ([`Lookup::Unknown`]): asking the action again could do it for the first time.
    Answer,
    /// The action answers `{ "program": "<id>", … }`; the step ends when that program ends. A
    /// lost answer cannot be found again ([`Lookup::Unknown`]).
    Program,
    /// As [`Follow::Program`], and the action starts that program for the step's key (the
    /// `request_key` it is given) with `ever_one_programs::Starter::start_keyed`, which records the
    /// key with the run that asked. A kind that wants its lost work found and cancelled declares
    /// this, and its action must start its program that way (spec 082 / H61): the lookup then
    /// answers from the key ([`StepEnv::program_by_key`]), and no program under the key means none
    /// was started.
    ProgramByKey,
}

/// How a step of a kind runs.
#[derive(Clone)]
pub enum Runner {
    /// One action of the owner, through the action layer.
    Action {
        /// The action's name (`deployments.deploy`).
        action: &'static str,
        /// The action's input from the step's resolved input (`request_key` is added).
        input: fn(&StepInput) -> Value,
        /// Where the result comes from.
        follow: Follow,
        /// The step's outputs from the action's answer (or, following a program, its outcome).
        outputs: fn(&Value) -> Map<String, Value>,
    },
    /// The kind's own code.
    Code(Arc<dyn StepRun>),
}

impl fmt::Debug for Runner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Action { action, follow, .. } => f
                .debug_struct("Action")
                .field("action", action)
                .field("follow", follow)
                .finish_non_exhaustive(),
            Self::Code(_) => f.write_str("Code"),
        }
    }
}

/// Which run, step and attempt an input belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRef {
    /// The workflow (`wfl_…`).
    pub workflow: String,
    /// The run (`wfr_…`).
    pub run: String,
    /// The step id.
    pub step: String,
    /// The attempt, from 1.
    pub attempt: u32,
}

/// What a step starts with: its inputs with every placeholder resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepInput {
    /// `with`, resolved.
    pub with: Value,
    /// `on`, resolved.
    pub on: Option<Target>,
    /// The idempotency key: `<run>:<step>:<attempt>`. The same key twice is one effect.
    pub key: String,
    /// Where it belongs.
    pub run: RunRef,
}

impl StepInput {
    /// The idempotency key of an attempt.
    #[must_use]
    pub fn key_of(run: &str, step: &str, attempt: u32) -> String {
        format!("{run}:{step}:{attempt}")
    }
}

/// What starting a step answered.
#[derive(Debug, Clone, PartialEq)]
pub enum Started {
    /// Finished at once, with these outputs.
    Done(Map<String, Value>),
    /// Working; look again with [`StepRun::poll`] and this handle.
    Running {
        /// The kind's own handle (opaque to the engine; stored with the step).
        handle: Value,
        /// When to look again.
        poll_after: Duration,
    },
}

/// What a kind found of the work an attempt's key started, without starting any
/// ([`StepRun::lookup`]): a cancel whose start's answer was lost reaches the work this way.
#[derive(Debug, Clone, PartialEq)]
pub enum Lookup {
    /// The work runs; cancel it with this handle.
    Running(Value),
    /// The work ended with these outputs.
    Done(Map<String, Value>),
    /// No work runs under the key: none was started, or it ended with nothing to keep.
    None,
    /// The kind cannot tell (the default): its work may still run.
    Unknown,
}

/// What looking at a running step answered.
#[derive(Debug, Clone, PartialEq)]
pub enum Polled {
    /// Still working.
    Running {
        /// When to look again.
        poll_after: Duration,
    },
    /// Finished, with these outputs.
    Done(Map<String, Value>),
    /// Failed.
    Failed {
        /// Why, in words (redacted before it is stored).
        reason: String,
        /// Another attempt may succeed.
        retryable: bool,
    },
}

/// Why a kind could not do what the engine asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StepFault {
    /// Try again later (the provider is busy, the network failed).
    #[error("{0}")]
    Transient(String),
    /// It will not work this way.
    #[error("{0}")]
    Permanent(String),
    /// The workflow may not do this (its saver lost the right).
    #[error("{0}")]
    Forbidden(String),
}

impl StepFault {
    /// The fault an action's error is: refusals stay refusals; a busy or failing dependency may
    /// pass; everything else will not.
    #[must_use]
    pub fn from_error(error: &OneError) -> Self {
        match error {
            OneError::Forbidden(why) => Self::Forbidden(why.clone()),
            OneError::Upstream { .. } | OneError::TooMany(_) | OneError::Conflict(_) => {
                Self::Transient(error.to_string())
            }
            other => Self::Permanent(other.to_string()),
        }
    }

    /// Whether another attempt may succeed.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(self, Self::Transient(_))
    }
}

/// A program's state as a step sees it: never the program's own state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramState {
    /// `running`, `waiting`, `succeeded`, `failed` or `canceled`.
    pub status: String,
    /// What a succeeded program answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Value>,
    /// Why a failed or canceled program ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ProgramState {
    /// Whether the program has ended.
    #[must_use]
    pub fn ended(&self) -> bool {
        matches!(self.status.as_str(), "succeeded" | "failed" | "canceled")
    }
}

/// The program an action started for a request key, found read-only
/// ([`StepEnv::program_by_key`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyedProgram {
    /// No program was started for the key (by this run, in its workspace).
    None,
    /// The program: its id and its state (running or waiting, or ended with its result).
    Found {
        /// The program's id (`prg_…`).
        id: String,
        /// Its state.
        state: ProgramState,
    },
    /// This environment cannot look programs up by key (the default).
    Unknown,
}

/// What a running step may ask of the engine (implemented by `flows`).
#[async_trait]
pub trait StepEnv: Send + Sync {
    /// Runs an action as the workflow (with its saver's rights), recorded with the workflow, the
    /// run and the step as provenance.
    ///
    /// # Errors
    /// The action's error.
    async fn invoke(&self, action: &str, input: Value) -> Result<Value, OneError>;

    /// A program's state, when the workspace has it.
    ///
    /// # Errors
    /// Storage failures.
    async fn program(&self, id: &str) -> Result<Option<ProgramState>, OneError>;

    /// The program an action started for request key `key` (spec 082 / H61), read-only: only a key
    /// of this step's own attempts, only in the run's workspace, and only a program started under
    /// the run's own keys (an action records the `request_key` it was given when it starts the
    /// program it answers, `ever_one_programs::Starter::start_keyed`). The runner of an action kind
    /// that declares [`Follow::ProgramByKey`] asks this in its [`StepKind::lookup`].
    /// [`KeyedProgram::Unknown`] by default.
    ///
    /// # Errors
    /// Storage failures.
    async fn program_by_key(&self, key: &str) -> Result<KeyedProgram, OneError> {
        let _ = key;
        Ok(KeyedProgram::Unknown)
    }

    /// Whether program `id` is this step's own to stop: in the run's workspace and started under
    /// this run's request key. A program another run or a person started, which an action merely
    /// answered, is not, nor is any program under no key, whoever started it (nothing tells it from
    /// the run's own). `false` by default: an environment that cannot tell never stops it.
    ///
    /// # Errors
    /// Storage failures.
    async fn started_here(&self, id: &str) -> Result<bool, OneError> {
        let _ = id;
        Ok(false)
    }

    /// Signals a program (`cancel`, `wake`).
    ///
    /// # Errors
    /// The program does not take the signal; storage failures.
    async fn signal(&self, id: &str, name: &str) -> Result<(), OneError>;

    /// Adds a line to the step's log (redacted before it is stored).
    fn log(&self, line: &str);

    /// Adds `line` to the step's log cut to at most `max` bytes, on a character boundary, once it
    /// is redacted (spec 082 / H61): only what comes from `line`'s first `max` bytes is kept, a
    /// secret value that starts before the cut as its marker, whole. Read [`CUT_MARGIN`] bytes past
    /// the cut, so a value that starts before it is in `line` whole. By default the line is logged
    /// whole: an environment that redacts its lines as it writes them must cut them once redacted,
    /// never before, and one that does not say how costs length, never a secret's head.
    fn log_cut(&self, line: &str, max: usize) {
        let _ = max;
        self.log(line);
    }

    /// Now, from the engine's clock.
    fn now(&self) -> OffsetDateTime;

    /// The run's workspace.
    fn workspace(&self) -> WorkspaceId;

    /// The account whose rights the run acts with (the workflow's saver), for a kind that tells
    /// that person something. `None` by default.
    fn saver(&self) -> Option<AccountId> {
        None
    }

    /// Publishes an event on the run's topic when the step commits (the outbox, in the step's
    /// transaction: a re-run step that did not commit publishes it once). Dropped by default.
    fn emit(&self, event_type: &str, data: Value) {
        let _ = (event_type, data);
    }
}

/// What a kind may read when a document is saved: actions as the saver, read-only.
#[async_trait]
pub trait CheckEnv: Send + Sync {
    /// Runs a read action as the saver.
    ///
    /// # Errors
    /// The action's error.
    async fn read(&self, action: &str, input: Value) -> Result<Value, OneError>;

    /// The workspace the document is saved in.
    fn workspace(&self) -> WorkspaceId;
}

/// One step of a document being saved, as a kind's check sees it.
#[derive(Debug, Clone, Copy)]
pub struct StepDoc<'a> {
    /// The step's id.
    pub id: &'a str,
    /// The step as written.
    pub step: &'a Step,
    /// The document's settings.
    pub settings: &'a Settings,
}

impl StepDoc<'_> {
    /// The JSON pointer of `suffix` inside this step (`/with/commit` → `/steps/deploy/with/commit`).
    #[must_use]
    pub fn path(&self, suffix: &str) -> String {
        format!("/steps/{}{suffix}", self.id)
    }
}

/// A kind's own save-time check (a verb the target cannot do: `verb.unsupported`).
#[async_trait]
pub trait StepCheck: Send + Sync {
    /// The problems of `step`; none by default.
    async fn check(&self, cx: &dyn CheckEnv, step: &StepDoc<'_>) -> Vec<Problem>;
}

/// A kind that runs its own code.
#[async_trait]
pub trait StepRun: Send + Sync {
    /// Save-time problems of a step of this kind (none by default).
    async fn check(&self, cx: &dyn CheckEnv, step: &StepDoc<'_>) -> Vec<Problem> {
        let _ = (cx, step);
        Vec::new()
    }

    /// Starts the step. Idempotent by `input.key`.
    ///
    /// # Errors
    /// [`StepFault`].
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault>;

    /// Looks at a running step.
    ///
    /// # Errors
    /// [`StepFault`].
    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault>;

    /// Stops a running step; a finished one is a success.
    ///
    /// # Errors
    /// [`StepFault`].
    async fn cancel(&self, cx: &dyn StepEnv, handle: &Value) -> Result<(), StepFault>;

    /// Finds, read-only, the work `input.key` started: never starts any. A cancel whose start's
    /// answer was lost with its transaction asks this, then cancels what it found. A kind whose
    /// work is what its step commits (an event, as `notify`'s) answers [`Lookup::None`]: a lost
    /// transaction told nobody. [`Lookup::Unknown`] by default.
    ///
    /// # Errors
    /// [`StepFault`].
    async fn lookup(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Lookup, StepFault> {
        let _ = (cx, input);
        Ok(Lookup::Unknown)
    }

    /// Whether the work `handle` names has stopped, after [`Self::cancel`] answered: the engine
    /// tries the step again only then. A kind whose cancel answers once the work has stopped
    /// keeps the default (`true`); one whose work winds down after it answers says so.
    ///
    /// # Errors
    /// [`StepFault`].
    async fn stopped(&self, cx: &dyn StepEnv, handle: &Value) -> Result<bool, StepFault> {
        let _ = (cx, handle);
        Ok(true)
    }
}

/// Holds an action that declares [`Follow::ProgramByKey`] to it (spec 082 / H61): right after its
/// start, the program found under the step's key must be the one it answered, or its lost work
/// would later read as never started. An environment that cannot look programs up by key cannot
/// hold it (its lookup then answers [`Lookup::Unknown`] too, which never reads as "not started"). A
/// promise not kept fails the step for good. The program the action answered is asked to stop, as
/// best it can be (it may not take `cancel`), only when it is the step's own
/// ([`StepEnv::started_here`]: under this run's request key); any other, another run's, a person's
/// or one under no key, keeps running and is never signalled.
async fn keyed_as_declared(
    env: &dyn StepEnv,
    action: &str,
    input: &StepInput,
    program: &str,
) -> Result<(), StepFault> {
    match env
        .program_by_key(&input.key)
        .await
        .map_err(|e| StepFault::from_error(&e))?
    {
        KeyedProgram::Unknown => Ok(()),
        KeyedProgram::Found { id, .. } if id == program => Ok(()),
        _ => {
            let what = if env.started_here(program).await.unwrap_or(false) {
                if env.signal(program, "cancel").await.is_ok() {
                    "that program was asked to stop"
                } else {
                    "that program could not be asked to stop"
                }
            } else {
                "it answered a program not started under the step's key, which keeps running"
            };
            Err(StepFault::Permanent(format!(
                "{action} did not record its request key: it says it starts its program for the step's key, but {program} is not found under it; {what}"
            )))
        }
    }
}

/// A registered kind: its spec, how it runs, and an extra save-time check.
#[derive(Clone)]
pub struct StepKind {
    /// What it is.
    pub spec: StepKindSpec,
    /// How it runs.
    pub runner: Runner,
    /// A save-time check besides a code runner's own.
    pub check: Option<Arc<dyn StepCheck>>,
}

impl fmt::Debug for StepKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StepKind")
            .field("spec", &self.spec)
            .field("runner", &self.runner)
            .field("check", &self.check.is_some())
            .finish()
    }
}

impl StepKind {
    /// A kind.
    #[must_use]
    pub const fn new(spec: StepKindSpec, runner: Runner) -> Self {
        Self {
            spec,
            runner,
            check: None,
        }
    }

    /// The kind with a save-time check.
    #[must_use]
    pub fn with_check(mut self, check: Arc<dyn StepCheck>) -> Self {
        self.check = Some(check);
        self
    }

    /// The kind's save-time problems for `step`.
    pub async fn check(&self, cx: &dyn CheckEnv, step: &StepDoc<'_>) -> Vec<Problem> {
        let mut problems = match &self.runner {
            Runner::Code(run) => run.check(cx, step).await,
            Runner::Action { .. } => Vec::new(),
        };
        if let Some(check) = &self.check {
            problems.extend(check.check(cx, step).await);
        }
        for problem in &mut problems {
            if problem.step.is_none() {
                problem.step = Some(step.id.to_owned());
            }
        }
        problems
    }

    /// Starts a step of this kind.
    ///
    /// # Errors
    /// [`StepFault`]; an action runner maps the action's error with [`StepFault::from_error`].
    pub async fn start(&self, env: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        match &self.runner {
            Runner::Code(run) => run.start(env, input).await,
            Runner::Action {
                action,
                input: make,
                follow,
                outputs,
            } => {
                let mut payload = make(input);
                if let Value::Object(map) = &mut payload {
                    map.insert("request_key".into(), Value::String(input.key.clone()));
                }
                let answer = env
                    .invoke(action, payload)
                    .await
                    .map_err(|e| StepFault::from_error(&e))?;
                match follow {
                    Follow::Answer => Ok(Started::Done(outputs(&answer))),
                    Follow::Program | Follow::ProgramByKey => {
                        let Some(program) = answer.get("program").and_then(Value::as_str) else {
                            return Err(StepFault::Permanent(format!(
                                "{action} answered no program to follow"
                            )));
                        };
                        if *follow == Follow::ProgramByKey {
                            keyed_as_declared(env, action, input, program).await?;
                        }
                        Ok(Started::Running {
                            handle: serde_json::json!({ "program": program, "answer": answer }),
                            poll_after: PROGRAM_POLL,
                        })
                    }
                }
            }
        }
    }

    /// Looks at a running step of this kind.
    ///
    /// # Errors
    /// [`StepFault`].
    pub async fn poll(&self, env: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        match &self.runner {
            Runner::Code(run) => run.poll(env, handle).await,
            Runner::Action { outputs, .. } => {
                let Some(program) = handle.get("program").and_then(Value::as_str) else {
                    return Err(StepFault::Permanent("the step has no program".into()));
                };
                let Some(state) = env
                    .program(program)
                    .await
                    .map_err(|e| StepFault::from_error(&e))?
                else {
                    return Ok(Polled::Failed {
                        reason: format!("the operation {program} is gone"),
                        retryable: false,
                    });
                };
                Ok(match state.status.as_str() {
                    "succeeded" => Polled::Done(outputs(
                        state
                            .outcome
                            .as_ref()
                            .or_else(|| handle.get("answer"))
                            .unwrap_or(&Value::Null),
                    )),
                    "failed" | "canceled" => Polled::Failed {
                        reason: state
                            .reason
                            .unwrap_or_else(|| format!("the operation {program} {}", state.status)),
                        retryable: false,
                    },
                    _ => Polled::Running {
                        poll_after: PROGRAM_POLL,
                    },
                })
            }
        }
    }

    /// Finds, read-only, the work `input.key` started ([`StepRun::lookup`]). An action runner never
    /// asks its action twice. Only an action that starts its program for the key and says so
    /// ([`Follow::ProgramByKey`]) is looked up, by that key ([`StepEnv::program_by_key`]): running,
    /// it is the work to cancel; ended with success, its outputs; ended otherwise, or none under
    /// the key, there is nothing to cancel or keep; an environment that cannot look programs up
    /// cannot tell. Any other action cannot tell ([`Lookup::Unknown`]): one that answers at once
    /// may have committed its work in its own transaction, and one that starts its program another
    /// way left no key to find it by.
    ///
    /// # Errors
    /// [`StepFault`].
    pub async fn lookup(&self, env: &dyn StepEnv, input: &StepInput) -> Result<Lookup, StepFault> {
        match &self.runner {
            Runner::Code(run) => run.lookup(env, input).await,
            Runner::Action { follow, .. } if *follow != Follow::ProgramByKey => Ok(Lookup::Unknown),
            Runner::Action { outputs, .. } => Ok(
                match env
                    .program_by_key(&input.key)
                    .await
                    .map_err(|e| StepFault::from_error(&e))?
                {
                    KeyedProgram::Unknown => Lookup::Unknown,
                    KeyedProgram::None => Lookup::None,
                    KeyedProgram::Found { id, state } => match state.status.as_str() {
                        "succeeded" => {
                            Lookup::Done(outputs(state.outcome.as_ref().unwrap_or(&Value::Null)))
                        }
                        "failed" | "canceled" => Lookup::None,
                        _ => Lookup::Running(serde_json::json!({ "program": id })),
                    },
                },
            ),
        }
    }

    /// Whether the work `handle` names has stopped after [`Self::cancel`] ([`StepRun::stopped`]).
    /// An action runner's followed program has stopped once it reports ended: its cancel only
    /// queues the signal, and the program may still be winding down.
    ///
    /// # Errors
    /// [`StepFault`].
    pub async fn stopped(&self, env: &dyn StepEnv, handle: &Value) -> Result<bool, StepFault> {
        match &self.runner {
            Runner::Code(run) => run.stopped(env, handle).await,
            Runner::Action { .. } => {
                let Some(program) = handle.get("program").and_then(Value::as_str) else {
                    return Ok(true);
                };
                Ok(env
                    .program(program)
                    .await
                    .map_err(|e| StepFault::from_error(&e))?
                    .is_none_or(|state| state.ended()))
            }
        }
    }

    /// Cancels a running step of this kind; a finished one is a success.
    ///
    /// # Errors
    /// [`StepFault`].
    pub async fn cancel(&self, env: &dyn StepEnv, handle: &Value) -> Result<(), StepFault> {
        match &self.runner {
            Runner::Code(run) => run.cancel(env, handle).await,
            Runner::Action { .. } => {
                let Some(program) = handle.get("program").and_then(Value::as_str) else {
                    return Ok(());
                };
                match env
                    .program(program)
                    .await
                    .map_err(|e| StepFault::from_error(&e))?
                {
                    Some(state) if !state.ended() => env
                        .signal(program, "cancel")
                        .await
                        .map_err(|e| StepFault::from_error(&e)),
                    _ => Ok(()),
                }
            }
        }
    }

    /// Whether `outputs` are among the declared ones, each of its declared kind.
    ///
    /// # Errors
    /// The first output that is not declared or not of its kind.
    pub fn outputs_match(&self, outputs: &Map<String, Value>) -> Result<(), String> {
        for (name, value) in outputs {
            let Some(declared) = self.spec.output(name) else {
                return Err(format!(
                    "{} gave an undeclared output `{name}`",
                    self.spec.id
                ));
            };
            if !declared.kind.accepts(value) {
                return Err(format!(
                    "{}'s output `{name}` is not {}",
                    self.spec.id,
                    declared.kind.as_str()
                ));
            }
        }
        Ok(())
    }
}

/// What registering a kind did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registered {
    /// The kind is new.
    Added,
    /// It replaced a fallback registration of the same id.
    Replaced,
    /// It was refused (the id is taken, or the spec is malformed).
    Refused(String),
}

impl Registered {
    /// Whether the kind is now the registered one.
    #[must_use]
    pub const fn taken(&self) -> bool {
        matches!(self, Self::Added | Self::Replaced)
    }
}

/// The slot step kinds are registered into. Cloning shares the same registry; it is filled while
/// plugins register and read afterwards.
#[derive(Clone, Default)]
pub struct FlowSteps {
    inner: Arc<RwLock<BTreeMap<&'static str, StepKind>>>,
}

impl fmt::Debug for FlowSteps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl FlowSteps {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a kind. An id is taken once: a second registration is refused, except that a
    /// registration that is not a fallback replaces a fallback one.
    #[must_use = "a refused registration means the kind is not there"]
    pub fn register(&self, spec: StepKindSpec, runner: Runner) -> Registered {
        self.register_kind(StepKind::new(spec, runner))
    }

    /// Registers a kind with its check. See [`FlowSteps::register`].
    #[must_use = "a refused registration means the kind is not there"]
    pub fn register_kind(&self, kind: StepKind) -> Registered {
        let spec = &kind.spec;
        if !valid_id(spec.id) {
            return Registered::Refused(format!("`{}` is not a step kind id", spec.id));
        }
        if spec.owner.is_empty() || spec.title.is_empty() {
            return Registered::Refused(format!("{} needs an owner and a title", spec.id));
        }
        if !spec.permission.is_empty() && !spec.permission.contains(':') {
            return Registered::Refused(format!(
                "{}'s permission `{}` is not `<plugin>:<verb>`",
                spec.id, spec.permission
            ));
        }
        if spec.timeout > spec.max_timeout {
            return Registered::Refused(format!("{}'s timeout is over its maximum", spec.id));
        }
        if let Some(name) = spec.carries.iter().find(|n| spec.output(n).is_none()) {
            return Registered::Refused(format!(
                "{} says its output `{name}` carries what it was given, but declares no such output",
                spec.id
            ));
        }
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        match map.get(spec.id) {
            None => {
                map.insert(spec.id, kind);
                Registered::Added
            }
            Some(existing) if existing.spec.fallback && !kind.spec.fallback => {
                map.insert(kind.spec.id, kind);
                Registered::Replaced
            }
            Some(existing) => Registered::Refused(format!(
                "step kind `{}` is already registered by {}",
                existing.spec.id, existing.spec.owner
            )),
        }
    }

    /// The kind `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<StepKind> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Every registered kind, by id.
    #[must_use]
    pub fn all(&self) -> Vec<StepKind> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// The registered ids, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FlowSteps, OnRule, Registered, Runner, StepEnv as _, StepKindSpec, ValueKind, cut, valid_id,
    };
    use crate::testing::{ScriptedStep, TestEnv};
    use serde_json::json;
    use std::sync::Arc;

    fn code() -> Runner {
        Runner::Code(Arc::new(ScriptedStep::new()))
    }

    /// A cut lands on a character boundary, never inside one.
    #[test]
    fn a_cut_lands_on_a_character_boundary() {
        assert_eq!(cut("abcdef", 4), "abcd");
        assert_eq!(cut("abc", 10), "abc");
        // `é` is two bytes: a cut inside it keeps neither.
        assert_eq!(cut("abé", 3), "ab");
        assert_eq!(cut("abé", 4), "abé");
    }

    /// By default `log_cut` logs the line whole. An environment that filters its lines as it writes
    /// them must cut a line once it is filtered, never before; one that does not say how logs the
    /// line whole, which costs length, never a secret's head. The failure it guards against: the
    /// line cut, then logged (`abc`).
    #[test]
    fn a_line_logged_cut_is_logged_whole_by_default() {
        let env = TestEnv::new();
        env.log_cut("abcdef", 3);
        assert_eq!(env.logs(), ["abcdef"]);
    }

    #[test]
    fn ids_are_snake_case_words() {
        for good in ["deploy", "run_command", "a1", &"a".repeat(40)] {
            assert!(valid_id(good), "{good}");
        }
        for bad in [
            "",
            "Deploy",
            "run command",
            "1a",
            "run-command",
            "a.b",
            &"a".repeat(41),
        ] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_second_registration_is_refused_but_one_over_a_fallback_replaces_it() {
        let steps = FlowSteps::new();
        let fake = StepKindSpec {
            fallback: true,
            ..StepKindSpec::new("deploy", "flow-steps-fake", "Deploy (fake)")
        };
        assert_eq!(steps.register(fake, code()), Registered::Added);
        // A second fallback does not replace the first.
        assert!(matches!(
            steps.register(
                StepKindSpec {
                    owner: "other-fake",
                    ..fake
                },
                code()
            ),
            Registered::Refused(_)
        ));
        assert_eq!(steps.get("deploy").unwrap().spec.owner, "flow-steps-fake");
        // The owner's registration replaces the fallback.
        let real = StepKindSpec::new("deploy", "deployments", "Deploy");
        assert_eq!(steps.register(real, code()), Registered::Replaced);
        assert_eq!(steps.get("deploy").unwrap().spec.owner, "deployments");
        // Control: once a real kind holds the id, nothing else takes it, fallback or not.
        assert!(matches!(
            steps.register(real, code()),
            Registered::Refused(_)
        ));
        assert!(matches!(
            steps.register(fake, code()),
            Registered::Refused(_)
        ));
        assert_eq!(steps.get("deploy").unwrap().spec.owner, "deployments");
        // A clone is the same registry.
        assert_eq!(steps.clone().ids(), vec!["deploy"]);
    }

    #[test]
    fn malformed_specs_are_refused() {
        let steps = FlowSteps::new();
        for spec in [
            StepKindSpec::new("Bad Id", "p", "T"),
            StepKindSpec::new("ok", "", "T"),
            StepKindSpec {
                permission: "nocolon",
                ..StepKindSpec::new("ok", "p", "T")
            },
            StepKindSpec {
                timeout: std::time::Duration::from_secs(10),
                max_timeout: std::time::Duration::from_secs(5),
                ..StepKindSpec::new("ok", "p", "T")
            },
        ] {
            assert!(
                matches!(steps.register(spec, code()), Registered::Refused(_)),
                "{spec:?}"
            );
        }
        assert_eq!(steps.ids(), [] as [&str; 0]);
    }

    #[test]
    fn a_kind_describes_itself_for_editors_and_agents() {
        let spec = StepKindSpec {
            on: OnRule::Resource(&["app"]),
            outputs: &[super::Output {
                name: "address",
                kind: ValueKind::String,
                description: "Where it answers.",
            }],
            permission: "deployments:deploy",
            ..StepKindSpec::new("deploy", "deployments", "Deploy")
        };
        let described = spec.describe();
        assert_eq!(described["on"], "resource");
        assert_eq!(described["on_kinds"], json!(["app"]));
        assert_eq!(described["outputs"][0]["name"], "address");
        assert_eq!(described["inputs"], json!({ "type": "object" }));
        assert!(ValueKind::String.accepts(&json!("x")) && !ValueKind::Number.accepts(&json!("x")));
    }

    /// A value is data at or below a pointer of `data`, never at or below one of `hosts`, and
    /// nothing is data by default.
    #[test]
    fn a_kind_says_which_of_its_parameters_are_only_data() {
        let spec = StepKindSpec {
            data: &["/title", "/inputs"],
            hosts: &["/inputs/url"],
            ..StepKindSpec::new("tell", "p", "Tell")
        };
        for at in ["/title", "/inputs", "/inputs/said", "/inputs/list/0"] {
            assert!(spec.is_data(at), "{at}");
        }
        for at in [
            "/titles",
            "/href",
            "/to/accounts/0",
            "/inputs/url",
            "/inputs/url/x",
            "",
        ] {
            assert!(!spec.is_data(at), "{at}");
        }
        assert!(!StepKindSpec::new("deploy", "p", "Deploy").is_data("/title"));
    }
}
