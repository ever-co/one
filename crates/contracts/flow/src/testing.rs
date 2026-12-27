//! Scripted providers and the kind conformance kit (feature `testing`).
//!
//! - [`TestEnv`]: a [`StepEnv`] and [`CheckEnv`] with scripted action answers and program states
//!   that records what a kind asked of it;
//! - [`ScriptedStep`]: a [`StepRun`] that records an effect per idempotency key, can be slow (a
//!   number of polls), fail, or (for the kit's own control) not be idempotent;
//! - [`ScriptedTrigger`]: a [`TriggerMatch`] that fires when every filter field equals the event's;
//! - [`ScriptedHold`]: a [`HoldProvider`] holding subjects until a time;
//! - [`conformance`]: the rules every kind follows (one effect per key, cancel of a finished
//!   handle succeeds, outputs as declared, a cancellable kind records its cancel).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::hold::{Hold, HoldProvider};
use crate::step::{
    CheckEnv, Polled, ProgramState, RunRef, Started, StepDoc, StepEnv, StepFault, StepInput,
    StepKind, StepRun,
};
use crate::trigger::{Fired, Subject, SubjectKind, TriggerMatch};
use crate::validate::Problem;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A scripted engine: answers actions and program states from a script, records the rest.
#[derive(Debug)]
pub struct TestEnv {
    workspace: WorkspaceId,
    now: Mutex<OffsetDateTime>,
    answers: Mutex<BTreeMap<String, Result<Value, String>>>,
    programs: Mutex<BTreeMap<String, ProgramState>>,
    invoked: Mutex<Vec<(String, Value)>>,
    signals: Mutex<Vec<(String, String)>>,
    logs: Mutex<Vec<String>>,
}

impl Default for TestEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl TestEnv {
    /// An environment for a fresh workspace, at the Unix epoch.
    #[must_use]
    pub fn new() -> Self {
        Self {
            workspace: WorkspaceId::new(),
            now: Mutex::new(OffsetDateTime::UNIX_EPOCH),
            answers: Mutex::new(BTreeMap::new()),
            programs: Mutex::new(BTreeMap::new()),
            invoked: Mutex::new(Vec::new()),
            signals: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
        }
    }

    /// Scripts `action`'s answer.
    pub fn answer(&self, action: &str, answer: Value) {
        lock(&self.answers).insert(action.to_owned(), Ok(answer));
    }

    /// Scripts `action` to fail as forbidden with `why`.
    pub fn refuse(&self, action: &str, why: &str) {
        lock(&self.answers).insert(action.to_owned(), Err(why.to_owned()));
    }

    /// Scripts program `id`'s state.
    pub fn set_program(&self, id: &str, state: ProgramState) {
        lock(&self.programs).insert(id.to_owned(), state);
    }

    /// Moves the clock.
    pub fn advance(&self, by: Duration) {
        let mut now = lock(&self.now);
        *now += by;
    }

    /// The actions invoked, in order, with their inputs.
    #[must_use]
    pub fn invoked(&self) -> Vec<(String, Value)> {
        lock(&self.invoked).clone()
    }

    /// The signals sent, in order: `(program, signal)`.
    #[must_use]
    pub fn signals(&self) -> Vec<(String, String)> {
        lock(&self.signals).clone()
    }

    /// The log lines, in order.
    #[must_use]
    pub fn logs(&self) -> Vec<String> {
        lock(&self.logs).clone()
    }

    fn scripted(&self, action: &str, input: Value) -> Result<Value, OneError> {
        lock(&self.invoked).push((action.to_owned(), input));
        match lock(&self.answers).get(action) {
            Some(Ok(answer)) => Ok(answer.clone()),
            Some(Err(why)) => Err(OneError::forbidden(why)),
            None => Err(OneError::not_found(format!("action {action}"))),
        }
    }
}

#[async_trait]
impl StepEnv for TestEnv {
    async fn invoke(&self, action: &str, input: Value) -> Result<Value, OneError> {
        self.scripted(action, input)
    }

    async fn program(&self, id: &str) -> Result<Option<ProgramState>, OneError> {
        Ok(lock(&self.programs).get(id).cloned())
    }

    async fn signal(&self, id: &str, name: &str) -> Result<(), OneError> {
        lock(&self.signals).push((id.to_owned(), name.to_owned()));
        if name == "cancel"
            && let Some(state) = lock(&self.programs).get_mut(id)
        {
            state.status = "canceled".into();
        }
        Ok(())
    }

    fn log(&self, line: &str) {
        lock(&self.logs).push(line.to_owned());
    }

    fn now(&self) -> OffsetDateTime {
        *lock(&self.now)
    }

    fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
}

#[async_trait]
impl CheckEnv for TestEnv {
    async fn read(&self, action: &str, input: Value) -> Result<Value, OneError> {
        self.scripted(action, input)
    }

    fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
}

/// Counts what a kind did per idempotency key, for the conformance kit.
pub trait EffectLog: Send + Sync {
    /// How many effects the key made.
    fn effects(&self, key: &str) -> usize;

    /// How many cancels reached the work the key started (`None`: the kind cannot tell).
    fn cancels(&self, key: &str) -> Option<usize> {
        let _ = key;
        None
    }

    /// The step with this key starts in a new transaction: what the kind published through the
    /// engine (its events) in an earlier one went with that transaction, since the engine starts
    /// a key again only when the earlier start did not commit. A log of effects outside the
    /// engine (a service's, a scripted kind's) keeps everything.
    fn begin(&self, key: &str) {
        let _ = key;
    }
}

#[derive(Debug, Default)]
struct Script {
    outputs: Map<String, Value>,
    polls: u32,
    idempotent: bool,
    fail: Option<String>,
    problems: Vec<Problem>,
    effects: Vec<String>,
    cancels: Vec<String>,
    progress: BTreeMap<String, u32>,
    ended: BTreeMap<String, bool>,
    canceled: std::collections::BTreeSet<String>,
}

/// A step kind's code that records an effect per key.
#[derive(Debug)]
pub struct ScriptedStep {
    script: Mutex<Script>,
}

impl Default for ScriptedStep {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedStep {
    /// Idempotent, finished at once, no outputs.
    #[must_use]
    pub fn new() -> Self {
        Self {
            script: Mutex::new(Script {
                idempotent: true,
                ..Script::default()
            }),
        }
    }

    /// Finishes with these outputs.
    #[must_use]
    pub fn with_outputs(self, outputs: &Value) -> Self {
        lock(&self.script).outputs = outputs.as_object().cloned().unwrap_or_default();
        self
    }

    /// Finishes after `polls` looks.
    #[must_use]
    pub fn slow(self, polls: u32) -> Self {
        lock(&self.script).polls = polls;
        self
    }

    /// Fails with `reason` when it finishes.
    #[must_use]
    pub fn failing(self, reason: &str) -> Self {
        lock(&self.script).fail = Some(reason.to_owned());
        self
    }

    /// Makes an effect each time it starts, whatever the key (breaks the rules, for controls).
    #[must_use]
    pub fn not_idempotent(self) -> Self {
        lock(&self.script).idempotent = false;
        self
    }

    /// Answers these problems when a step of it is saved.
    #[must_use]
    pub fn with_problems(self, problems: Vec<Problem>) -> Self {
        lock(&self.script).problems = problems;
        self
    }

    /// The keys of every effect, in order.
    #[must_use]
    pub fn effects(&self) -> Vec<String> {
        lock(&self.script).effects.clone()
    }

    /// The keys of every cancel that reached running work, in order.
    #[must_use]
    pub fn cancels(&self) -> Vec<String> {
        lock(&self.script).cancels.clone()
    }

    fn finish(script: &Script, key: &str) -> Polled {
        if script.canceled.contains(key) {
            return Polled::Failed {
                reason: "canceled".into(),
                retryable: false,
            };
        }
        script.fail.as_ref().map_or_else(
            || Polled::Done(script.outputs.clone()),
            |reason| Polled::Failed {
                reason: reason.clone(),
                retryable: false,
            },
        )
    }
}

impl EffectLog for ScriptedStep {
    fn effects(&self, key: &str) -> usize {
        lock(&self.script)
            .effects
            .iter()
            .filter(|k| *k == key)
            .count()
    }

    fn cancels(&self, key: &str) -> Option<usize> {
        Some(
            lock(&self.script)
                .cancels
                .iter()
                .filter(|k| *k == key)
                .count(),
        )
    }
}

#[async_trait]
impl StepRun for ScriptedStep {
    async fn check(&self, _cx: &dyn CheckEnv, step: &StepDoc<'_>) -> Vec<Problem> {
        lock(&self.script)
            .problems
            .iter()
            .cloned()
            .map(|mut p| {
                p.path = step.path(&p.path);
                p
            })
            .collect()
    }

    async fn start(&self, _cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let mut script = lock(&self.script);
        let seen = script.effects.contains(&input.key);
        if !seen || !script.idempotent {
            script.effects.push(input.key.clone());
        }
        let handle = json!({ "key": input.key });
        if script.polls == 0 && script.fail.is_none() {
            script.ended.insert(input.key.clone(), true);
            return Ok(Started::Done(script.outputs.clone()));
        }
        if script.ended.get(&input.key).copied().unwrap_or(false) && script.idempotent {
            return match Self::finish(&script, &input.key) {
                Polled::Done(outputs) => Ok(Started::Done(outputs)),
                _ => Ok(Started::Running {
                    handle,
                    poll_after: Duration::ZERO,
                }),
            };
        }
        script.ended.entry(input.key.clone()).or_insert(false);
        Ok(Started::Running {
            handle,
            poll_after: Duration::ZERO,
        })
    }

    async fn poll(&self, _cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let key = handle
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| StepFault::Permanent("no key in the handle".into()))?
            .to_owned();
        let mut script = lock(&self.script);
        if script.ended.get(&key).copied().unwrap_or(false) {
            return Ok(Self::finish(&script, &key));
        }
        let progress = script.progress.entry(key.clone()).or_insert(0);
        *progress += 1;
        if *progress >= script.polls {
            script.ended.insert(key.clone(), true);
            return Ok(Self::finish(&script, &key));
        }
        Ok(Polled::Running {
            poll_after: Duration::ZERO,
        })
    }

    async fn cancel(&self, _cx: &dyn StepEnv, handle: &Value) -> Result<(), StepFault> {
        let Some(key) = handle.get("key").and_then(Value::as_str) else {
            return Ok(());
        };
        let mut script = lock(&self.script);
        if script.ended.get(key).copied().unwrap_or(true) {
            return Ok(());
        }
        script.cancels.push(key.to_owned());
        script.ended.insert(key.to_owned(), true);
        script.canceled.insert(key.to_owned());
        Ok(())
    }
}

/// An event kind's matcher for tests: fires when every filter field equals the event's data at
/// that field. Its fields are the event's data; its bucket is `data.bucket` (else the event id);
/// its subject is `data.subject` (`{ "kind": "resource", "id": "…" }`) when present.
#[derive(Debug, Default)]
pub struct ScriptedTrigger;

impl ScriptedTrigger {
    /// The matcher.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl TriggerMatch for ScriptedTrigger {
    fn matches(&self, filter: &Value, event: &Event) -> Option<Fired> {
        let data = event.data.as_object()?;
        if let Some(filter) = filter.as_object() {
            for (key, wanted) in filter {
                if data.get(key) != Some(wanted) {
                    return None;
                }
            }
        }
        let subject = data
            .get("subject")
            .and_then(|s| serde_json::from_value::<Subject>(s.clone()).ok());
        Some(Fired {
            fields: data.clone(),
            subject,
            bucket: data
                .get("bucket")
                .and_then(Value::as_str)
                .map_or_else(|| event.id.to_string(), str::to_owned),
        })
    }
}

/// A hold provider that holds the subjects it is told to, until a time (or with no end).
#[derive(Debug)]
pub struct ScriptedHold {
    id: &'static str,
    held: Mutex<Vec<(Subject, Option<OffsetDateTime>)>>,
}

impl ScriptedHold {
    /// A provider named `id`.
    #[must_use]
    pub const fn named(id: &'static str) -> Self {
        Self {
            id,
            held: Mutex::new(Vec::new()),
        }
    }

    /// Holds `subject` until `until` (`None`: no known end), replacing an earlier hold of it.
    pub fn hold(&self, subject: Subject, until: Option<OffsetDateTime>) {
        let mut held = lock(&self.held);
        held.retain(|(s, _)| *s != subject);
        held.push((subject, until));
    }

    /// Releases `subject`.
    pub fn release(&self, subject: &Subject) {
        lock(&self.held).retain(|(s, _)| s != subject);
    }

    /// A resource subject (a shorthand for tests).
    #[must_use]
    pub fn resource(id: &str) -> Subject {
        Subject {
            kind: SubjectKind::Resource,
            id: id.to_owned(),
        }
    }
}

#[async_trait]
impl HoldProvider for ScriptedHold {
    fn id(&self) -> &'static str {
        self.id
    }

    async fn held(
        &self,
        _workspace: WorkspaceId,
        subject: &Subject,
        at: OffsetDateTime,
    ) -> Option<Hold> {
        let held = lock(&self.held);
        let (_, until) = held.iter().find(|(s, _)| s == subject)?;
        if until.is_some_and(|until| until <= at) {
            return None;
        }
        Some(Hold {
            until: *until,
            reason: "held by a script".into(),
            by: self.id.to_owned(),
        })
    }
}

/// A sample input for a kind's conformance run.
#[must_use]
pub fn sample_input(with: Value, key_suffix: &str) -> StepInput {
    let run = format!("wfr_conformance{key_suffix}");
    StepInput {
        with,
        on: None,
        key: StepInput::key_of(&run, "step", 1),
        run: RunRef {
            workflow: "wfl_conformance".into(),
            run,
            step: "step".into(),
            attempt: 1,
        },
    }
}

/// Starts a step and looks at it until it ends (at most 1,000 looks, without waiting).
///
/// # Errors
/// The kind's fault, or a step that never ends.
pub async fn drive(
    kind: &StepKind,
    env: &dyn StepEnv,
    input: &StepInput,
) -> Result<(Polled, Option<Value>), String> {
    match kind.start(env, input).await.map_err(|e| e.to_string())? {
        Started::Done(outputs) => Ok((Polled::Done(outputs), None)),
        Started::Running { handle, .. } => {
            for _ in 0..1_000 {
                match kind.poll(env, &handle).await.map_err(|e| e.to_string())? {
                    Polled::Running { .. } => {}
                    ended => return Ok((ended, Some(handle))),
                }
            }
            Err(format!("{} never finished", kind.spec.id))
        }
    }
}

/// The rules every kind follows, on `input` (and a second key derived from it):
///
/// 1. starting the same key twice makes one effect;
/// 2. the outputs are declared, each of its declared kind;
/// 3. cancelling a finished handle succeeds;
/// 4. a `cancellable` kind that reports cancels records exactly one for running work it was asked
///    to stop.
///
/// # Errors
/// Every rule the kind broke, in words.
pub async fn conformance(
    kind: &StepKind,
    env: &dyn StepEnv,
    input: &StepInput,
    log: &dyn EffectLog,
) -> Result<(), Vec<String>> {
    let mut broken = Vec::new();
    let id = kind.spec.id;
    log.begin(&input.key);
    let first = drive(kind, env, input).await;
    log.begin(&input.key);
    let second = drive(kind, env, input).await;
    let effects = log.effects(&input.key);
    if effects != 1 {
        broken.push(format!("{id}: one key made {effects} effects (want 1)"));
    }
    for result in [&first, &second] {
        match result {
            Ok((Polled::Done(outputs), _)) => {
                if let Err(why) = kind.outputs_match(outputs) {
                    broken.push(why);
                }
            }
            Ok((Polled::Failed { .. } | Polled::Running { .. }, _)) => {}
            Err(why) => broken.push(format!("{id}: {why}")),
        }
    }
    if let Ok((_, Some(handle))) = &first
        && let Err(why) = kind.cancel(env, handle).await
    {
        broken.push(format!("{id}: cancelling a finished step failed: {why}"));
    }
    if kind.spec.cancellable {
        let mut other = input.clone();
        other.key = format!("{}:cancel", input.key);
        if let Ok(Started::Running { handle, .. }) = kind.start(env, &other).await {
            if let Err(why) = kind.cancel(env, &handle).await {
                broken.push(format!("{id}: cancelling running work failed: {why}"));
            }
            if let Some(cancels) = log.cancels(&other.key)
                && cancels != 1
            {
                broken.push(format!(
                    "{id}: a cancel reached the work {cancels} times (want 1)"
                ));
            }
        }
    }
    if broken.is_empty() {
        Ok(())
    } else {
        Err(broken)
    }
}

#[cfg(test)]
mod tests {
    use super::{ScriptedStep, TestEnv, conformance, sample_input};
    use crate::step::{Follow, Output, ProgramState, Runner, StepKind, StepKindSpec, ValueKind};
    use serde_json::{Map, Value, json};
    use std::sync::Arc;

    fn kind(run: Arc<ScriptedStep>, cancellable: bool) -> StepKind {
        StepKind::new(
            StepKindSpec {
                cancellable,
                outputs: &[Output {
                    name: "address",
                    kind: ValueKind::String,
                    description: "Where it answers.",
                }],
                ..StepKindSpec::new("deploy", "test", "Deploy")
            },
            Runner::Code(run),
        )
    }

    #[tokio::test]
    async fn the_kit_fails_a_kind_that_makes_two_effects_for_one_key() {
        let env = TestEnv::new();
        let input = sample_input(json!({}), "a");
        let sloppy = Arc::new(ScriptedStep::new().not_idempotent());
        let broken = conformance(&kind(sloppy.clone(), false), &env, &input, sloppy.as_ref())
            .await
            .unwrap_err();
        assert!(broken[0].contains("2 effects"), "{broken:?}");
        // Control: an idempotent kind, slow and cancellable, passes.
        let good = Arc::new(
            ScriptedStep::new()
                .slow(3)
                .with_outputs(&json!({ "address": "https://a.example" })),
        );
        conformance(&kind(good.clone(), true), &env, &input, good.as_ref())
            .await
            .unwrap();
        assert_eq!(
            good.cancels().len(),
            1,
            "the cancellable kind recorded its cancel"
        );
    }

    #[tokio::test]
    async fn the_kit_fails_undeclared_or_mistyped_outputs() {
        let env = TestEnv::new();
        let input = sample_input(json!({}), "b");
        for outputs in [json!({ "surprise": 1 }), json!({ "address": 7 })] {
            let run = Arc::new(ScriptedStep::new().with_outputs(&outputs));
            assert!(
                conformance(&kind(run.clone(), false), &env, &input, run.as_ref())
                    .await
                    .is_err(),
                "{outputs}"
            );
        }
    }

    fn outputs_of(answer: &Value) -> Map<String, Value> {
        let mut out = Map::new();
        if let Some(address) = answer.get("address") {
            out.insert("address".into(), address.clone());
        }
        out
    }

    #[tokio::test]
    async fn an_action_runner_passes_the_request_key_and_follows_its_program() {
        let env = TestEnv::new();
        let spec = StepKindSpec {
            outputs: &[Output {
                name: "address",
                kind: ValueKind::String,
                description: "",
            }],
            cancellable: true,
            ..StepKindSpec::new("deploy", "deployments", "Deploy")
        };
        let kind = StepKind::new(
            spec,
            Runner::Action {
                action: "deployments.deploy",
                input: |input| json!({ "commit": input.with["commit"] }),
                follow: Follow::Program,
                outputs: outputs_of,
            },
        );
        env.answer("deployments.deploy", json!({ "program": "prg_1" }));
        env.set_program(
            "prg_1",
            ProgramState {
                status: "running".into(),
                outcome: None,
                reason: None,
            },
        );
        let input = sample_input(json!({ "commit": "abc" }), "c");
        let started = kind.start(&env, &input).await.unwrap();
        let crate::step::Started::Running { handle, .. } = started else {
            panic!("follows the program");
        };
        let (action, sent) = env.invoked().remove(0);
        assert_eq!(action, "deployments.deploy");
        assert_eq!(sent["request_key"], json!(input.key));
        assert_eq!(sent["commit"], "abc");
        assert!(matches!(
            kind.poll(&env, &handle).await.unwrap(),
            crate::step::Polled::Running { .. }
        ));
        // Cancel signals the running program once; a finished one is left alone.
        kind.cancel(&env, &handle).await.unwrap();
        kind.cancel(&env, &handle).await.unwrap();
        assert_eq!(
            env.signals(),
            vec![("prg_1".to_owned(), "cancel".to_owned())]
        );
        // It has stopped only once its program reports ended, not when the signal is queued
        // (control: ended, it has stopped).
        assert!(kind.stopped(&env, &handle).await.unwrap(), "canceled");
        env.set_program(
            "prg_1",
            ProgramState {
                status: "running".into(),
                outcome: None,
                reason: None,
            },
        );
        assert!(
            !kind.stopped(&env, &handle).await.unwrap(),
            "still winding down"
        );
        env.set_program(
            "prg_1",
            ProgramState {
                status: "succeeded".into(),
                outcome: Some(json!({ "address": "https://a.example" })),
                reason: None,
            },
        );
        assert_eq!(
            kind.poll(&env, &handle).await.unwrap(),
            crate::step::Polled::Done(outputs_of(&json!({ "address": "https://a.example" })))
        );
        // A refusal is a refusal.
        env.refuse("deployments.deploy", "no");
        assert!(matches!(
            kind.start(&env, &input).await,
            Err(crate::step::StepFault::Forbidden(_))
        ));
    }
}
