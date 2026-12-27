//! The fake kinds and their shared, in-process state.
//!
//! Each step kind is a small machine over [`Fake`]: starting a key records one effect (a second
//! start of the same key answers what the first did), a script makes a kind slow (a number of
//! polls) or fail (a number of times), and cancelling running work records one cancel. What a
//! test or a demo reads back is [`Fake::effects`] and [`Fake::cancels`], per workspace. `deploy`,
//! `rollback` and `restart` also act at a `fake` workload target when the installation has one
//! ([`crate::target`]), and are done only once it was seen holding what they did.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Event, WorkspaceId};
use ever_one_flow_api::step::{OnRule, Output, ValueKind};
use ever_one_flow_api::trigger::{Fired, Subject, TriggerKindSpec, TriggerMatch, TriggerSource};
use ever_one_flow_api::{
    Hold, HoldProvider, Polled, StepEnv, StepFault, StepInput, StepKindSpec, StepRun,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::target::{AtTarget, Ledger, Seen};

/// The plugin's id, as the owner of its kinds.
pub(crate) const OWNER: &str = "flow-steps-fake";
/// The permission a workflow's saver needs for any fake step (admins and owners by default).
pub(crate) const PERMISSION: &str = "flow-steps-fake:run";
/// The event type of the fake trigger.
pub const EVENT: &str = "fake.event";

/// One effect a fake step made.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Effect {
    /// The idempotency key that made it.
    pub key: String,
    /// The step kind.
    pub kind: &'static str,
    /// What it acted on (the resolved `on`), if anything.
    pub target: Option<String>,
    /// The resolved `with`.
    pub with: Value,
    /// The workflow, run, step and attempt.
    pub run: Value,
}

#[derive(Debug, Clone, Default)]
struct Progress {
    polls_left: u32,
    failing: bool,
    canceled: bool,
    done: bool,
    /// Where it stands at its workload target.
    target: AtItsTarget,
    outputs: Map<String, Value>,
    /// What the start said (logged, and quoted in a scripted failure).
    say: Option<String>,
}

/// Where work stands at its workload target: until the target is seen holding what it did,
/// the work is not done, and a cancel still reaches it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum AtItsTarget {
    /// No target was asked, or it was seen holding what the work did.
    #[default]
    Settled,
    /// The target was asked and not yet seen holding it.
    Waiting,
}

impl Progress {
    fn waiting(&self) -> bool {
        self.target == AtItsTarget::Waiting
    }
}

/// How a kind behaves in a workspace until the script changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Script {
    fail: u32,
    slow: u32,
    say: Option<String>,
    /// How the process a deploy asks its workload target for behaves (the conformance image
    /// contract's `crash-loop`, `probe-fails`; healthy when absent).
    behavior: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    effects: Vec<(WorkspaceId, Effect)>,
    cancels: Vec<(WorkspaceId, String)>,
    progress: BTreeMap<String, Progress>,
    scripts: BTreeMap<(WorkspaceId, &'static str), Script>,
    holds: Vec<(WorkspaceId, Subject, Option<OffsetDateTime>)>,
    serial: u64,
}

/// The process's fake state. Cloning shares it, so a test reaches the state every app of the
/// process registered.
#[derive(Debug, Clone, Default)]
pub struct Fake {
    state: Arc<Mutex<State>>,
    /// What the stand-ins asked a workload target for, shared as the effects are.
    pub(crate) ledger: Ledger,
}

/// The process's one [`Fake`].
#[must_use]
pub fn shared() -> Fake {
    static FAKE: OnceLock<Fake> = OnceLock::new();
    FAKE.get_or_init(Fake::default).clone()
}

impl Fake {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes `kind`'s next `fail` starts in `workspace` fail and every start take `slow` polls.
    pub fn script(&self, workspace: WorkspaceId, kind: &str, fail: u32, slow: u32) {
        self.script_saying(workspace, kind, fail, slow, None);
    }

    /// [`Self::script`], and each start logs `say`, one log line per line of it, which a scripted
    /// failure quotes whole (a test makes a step print a value, a secret one included).
    pub fn script_saying(
        &self,
        workspace: WorkspaceId,
        kind: &str,
        fail: u32,
        slow: u32,
        say: Option<String>,
    ) {
        if let Some(kind) = KINDS.iter().find(|k| k.id == kind).map(|k| k.id) {
            self.lock().scripts.insert(
                (workspace, kind),
                Script {
                    fail,
                    slow,
                    say,
                    behavior: None,
                },
            );
        }
    }

    /// Makes the process `kind`'s next starts in `workspace` ask the workload target for behave as
    /// `behavior` says (`crash-loop`, `probe-fails`; healthy when `None`), until the script
    /// changes.
    pub fn behave(&self, workspace: WorkspaceId, kind: &str, behavior: Option<String>) {
        if let Some(kind) = KINDS.iter().find(|k| k.id == kind).map(|k| k.id) {
            self.lock()
                .scripts
                .entry((workspace, kind))
                .or_default()
                .behavior = behavior;
        }
    }

    /// How the process `kind` asks for in `workspace` behaves, when a script says.
    fn behavior(&self, workspace: WorkspaceId, kind: &str) -> Option<String> {
        self.lock()
            .scripts
            .iter()
            .find(|((w, k), _)| *w == workspace && *k == kind)
            .and_then(|(_, s)| s.behavior.clone())
    }

    /// What the start of `key` said, if its script says anything.
    fn said(&self, key: &str) -> Option<String> {
        self.lock().progress.get(key).and_then(|p| p.say.clone())
    }

    /// Whether `key`'s work may act at a workload target: started, neither a scripted failure nor
    /// canceled.
    fn reaches_target(&self, key: &str) -> bool {
        self.lock()
            .progress
            .get(key)
            .is_some_and(|p| !p.failing && !p.canceled)
    }

    /// Whether `key`'s work waits for its workload target.
    fn waiting(&self, key: &str) -> bool {
        self.lock().progress.get(key).is_some_and(Progress::waiting)
    }

    /// Says whether `key`'s work waits for its workload target; what it answers now.
    fn wait_for_target(&self, key: &str, waiting: bool) -> Option<Polled> {
        let mut state = self.lock();
        let progress = state.progress.get_mut(key)?;
        progress.target = if waiting {
            AtItsTarget::Waiting
        } else {
            AtItsTarget::Settled
        };
        Some(Self::answer(progress))
    }

    /// Holds `subject` of `workspace` until `until` (`None`: no known end).
    pub fn hold(&self, workspace: WorkspaceId, subject: Subject, until: Option<OffsetDateTime>) {
        let mut state = self.lock();
        state
            .holds
            .retain(|(w, s, _)| !(*w == workspace && *s == subject));
        state.holds.push((workspace, subject, until));
    }

    /// Releases `subject` of `workspace`.
    pub fn release(&self, workspace: WorkspaceId, subject: &Subject) {
        self.lock()
            .holds
            .retain(|(w, s, _)| !(*w == workspace && s == subject));
    }

    /// The effects made in `workspace`, in order (only those of `key` when given).
    #[must_use]
    pub fn effects(&self, workspace: WorkspaceId, key: Option<&str>) -> Vec<Effect> {
        self.lock()
            .effects
            .iter()
            .filter(|(w, e)| *w == workspace && key.is_none_or(|k| e.key == k))
            .map(|(_, e)| e.clone())
            .collect()
    }

    /// The keys whose running work a cancel reached in `workspace`, in order.
    #[must_use]
    pub fn cancels(&self, workspace: WorkspaceId) -> Vec<String> {
        self.lock()
            .cancels
            .iter()
            .filter(|(w, _)| *w == workspace)
            .map(|(_, k)| k.clone())
            .collect()
    }

    fn outputs(kind: &str, target: Option<&str>, serial: u64) -> Map<String, Value> {
        let out = match kind {
            "deploy" => json!({
                "address": format!("https://{}.fake.test", target.unwrap_or("app").replace('_', "-")),
                "release": format!("rel_fake{serial}"),
            }),
            "rollback" => json!({ "release": format!("rel_fake{serial}") }),
            "backup" => json!({ "backup": format!("bkp_fake{serial}") }),
            "restart" => json!({ "status": "running" }),
            "run_command" => json!({ "exit_code": 0 }),
            _ => json!({}),
        };
        out.as_object().cloned().unwrap_or_default()
    }

    fn start(&self, kind: &'static str, workspace: WorkspaceId, input: &StepInput) -> Polled {
        let mut state = self.lock();
        if let Some(progress) = state.progress.get(&input.key) {
            return Self::answer(progress);
        }
        let script = state
            .scripts
            .get(&(workspace, kind))
            .cloned()
            .unwrap_or_default();
        let failing = script.fail > 0;
        if failing && let Some(s) = state.scripts.get_mut(&(workspace, kind)) {
            s.fail -= 1;
        }
        state.serial += 1;
        let serial = state.serial;
        let target = input.on.as_ref().map(|t| t.id().to_owned());
        let progress = Progress {
            polls_left: script.slow,
            failing,
            canceled: false,
            done: script.slow == 0 && !failing,
            target: AtItsTarget::Settled,
            outputs: Self::outputs(kind, target.as_deref(), serial),
            say: script.say,
        };
        state.effects.push((
            workspace,
            Effect {
                key: input.key.clone(),
                kind,
                target,
                with: input.with.clone(),
                run: serde_json::to_value(&input.run).unwrap_or_default(),
            },
        ));
        let answer = Self::answer(&progress);
        state.progress.insert(input.key.clone(), progress);
        answer
    }

    fn answer(progress: &Progress) -> Polled {
        if progress.canceled {
            Polled::Failed {
                reason: "canceled".into(),
                retryable: false,
            }
        } else if progress.done && !progress.waiting() {
            Polled::Done(progress.outputs.clone())
        } else if progress.failing && progress.polls_left == 0 {
            Polled::Failed {
                reason: progress.say.as_ref().map_or_else(
                    || "a scripted failure".to_owned(),
                    |say| format!("a scripted failure: {say}"),
                ),
                retryable: true,
            }
        } else {
            Polled::Running {
                poll_after: Duration::from_secs(1),
            }
        }
    }

    fn poll(&self, key: &str) -> Option<Polled> {
        let mut state = self.lock();
        let progress = state.progress.get_mut(key)?;
        if !progress.done && !progress.canceled && progress.polls_left > 0 {
            progress.polls_left -= 1;
            if progress.polls_left == 0 && !progress.failing {
                progress.done = true;
            }
        }
        Some(Self::answer(progress))
    }

    /// Cancels `key`'s running work: whether a cancel reached it (now or before), so what it did
    /// at a workload target is put back.
    fn cancel(&self, workspace: WorkspaceId, key: &str) -> bool {
        let mut state = self.lock();
        let Some(progress) = state.progress.get_mut(key) else {
            return false;
        };
        if progress.canceled {
            return true;
        }
        let finished = (progress.done && !progress.waiting())
            || (progress.failing && progress.polls_left == 0);
        if finished {
            return false;
        }
        progress.canceled = true;
        state.cancels.push((workspace, key.to_owned()));
        true
    }

    fn held(&self, workspace: WorkspaceId, subject: &Subject, at: OffsetDateTime) -> Option<Hold> {
        let state = self.lock();
        let (_, _, until) = state
            .holds
            .iter()
            .find(|(w, s, _)| *w == workspace && s == subject)?;
        if until.is_some_and(|until| until <= at) {
            return None;
        }
        Some(Hold {
            until: *until,
            reason: "held by the fake's script".into(),
            by: OWNER.into(),
        })
    }
}

fn string_input(name: &str, description: &str) -> Value {
    json!({ "type": "object", "additionalProperties": false,
            "properties": { name: { "type": "string", "maxLength": 200, "description": description } } })
}

const fn fake(spec: &StepKindSpec) -> StepKindSpec {
    StepKindSpec {
        permission: PERMISSION,
        on: OnRule::Resource(&[]),
        cancellable: true,
        fallback: true,
        ..*spec
    }
}

const ADDRESS: Output = Output {
    name: "address",
    kind: ValueKind::String,
    description: "Where the deployed resource answers.",
};
const RELEASE: Output = Output {
    name: "release",
    kind: ValueKind::String,
    description: "The release now current.",
};

/// The fake step kinds: fallbacks the owning plugins' registrations replace.
pub(crate) const KINDS: &[StepKindSpec] = &[
    fake(&StepKindSpec {
        sentence: "Deploy {on} at {with.commit}",
        inputs: || string_input("commit", "The commit to deploy (default: the latest)."),
        outputs: &[ADDRESS, RELEASE],
        undo: Some("rollback"),
        commits: &["/commit"],
        ..StepKindSpec::new("deploy", OWNER, "Deploy (fake)")
    }),
    fake(&StepKindSpec {
        sentence: "Roll back {on}",
        inputs: || {
            json!({ "type": "object", "additionalProperties": false, "properties": {
                "data": { "type": "boolean", "description": "Roll back the data too." },
                "release": { "type": "string", "maxLength": 64, "description": "The release to go back to (default: the previous)." }
            } })
        },
        outputs: &[RELEASE],
        ..StepKindSpec::new("rollback", OWNER, "Roll back (fake)")
    }),
    fake(&StepKindSpec {
        sentence: "Back up {on}",
        inputs: || {
            json!({ "type": "object", "additionalProperties": false, "properties": {
                "scope": { "enum": ["databases", "files", "everything"] }
            } })
        },
        outputs: &[Output {
            name: "backup",
            kind: ValueKind::String,
            description: "The backup made.",
        }],
        undo: Some("restore"),
        ..StepKindSpec::new("backup", OWNER, "Back up (fake)")
    }),
    fake(&StepKindSpec {
        sentence: "Restore {on} from {with.backup}",
        inputs: || string_input("backup", "The backup to restore."),
        ..StepKindSpec::new("restore", OWNER, "Restore (fake)")
    }),
    fake(&StepKindSpec {
        sentence: "Restart {on}",
        inputs: || json!({ "type": "object", "additionalProperties": false, "properties": {} }),
        outputs: &[Output {
            name: "status",
            kind: ValueKind::String,
            description: "Its state after the restart.",
        }],
        ..StepKindSpec::new("restart", OWNER, "Restart (fake)")
    }),
    fake(&StepKindSpec {
        sentence: "Run {with.command} in {on}",
        inputs: || {
            json!({ "type": "object", "additionalProperties": false, "required": ["command"],
                    "properties": { "command": { "type": "string", "minLength": 1, "maxLength": 4096 } } })
        },
        outputs: &[Output {
            name: "exit_code",
            kind: ValueKind::Number,
            description: "The command's exit code.",
        }],
        ..StepKindSpec::new("run_command", OWNER, "Run a command (fake)")
    }),
];

/// One fake step kind's code.
pub(crate) struct FakeStep {
    pub(crate) kind: &'static str,
    pub(crate) fake: Fake,
    /// The workload target `deploy`, `rollback` and `restart` act at, when there is one.
    pub(crate) at: AtTarget,
}

impl FakeStep {
    /// Records what the target was seen doing with `key`'s work; what the work answers now. A
    /// process that never becomes ready fails the step.
    fn settle(&self, key: &str, seen: Seen) -> Result<Option<Polled>, StepFault> {
        match seen {
            Seen::Holds => Ok(self.fake.wait_for_target(key, false)),
            Seen::NotYet => Ok(self.fake.wait_for_target(key, true)),
            Seen::Never(why) => Err(StepFault::Permanent(why)),
        }
    }
}

fn key_of(handle: &Value) -> Result<&str, StepFault> {
    handle
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| StepFault::Permanent("the handle names no key".into()))
}

#[async_trait]
impl StepRun for FakeStep {
    async fn start(
        &self,
        cx: &dyn StepEnv,
        input: &StepInput,
    ) -> Result<ever_one_flow_api::step::Started, StepFault> {
        cx.log(&format!("{} (fake) for {}", self.kind, input.key));
        let mut polled = self.fake.start(self.kind, cx.workspace(), input);
        if let Some(say) = self.fake.said(&input.key) {
            // One log line per line, as a step's output reaches its log.
            for line in say.lines() {
                cx.log(line);
            }
        }
        let behavior = self.fake.behavior(cx.workspace(), self.kind);
        if self.fake.reaches_target(&input.key)
            && let Some(seen) = self
                .at
                .carry_out(self.kind, cx.workspace(), input, behavior.as_deref())
                .await?
        {
            cx.log(&format!(
                "at the workload target {}",
                crate::target::target_id(cx.workspace())
            ));
            polled = self.settle(&input.key, seen)?.unwrap_or(polled);
        }
        Ok(match polled {
            Polled::Done(outputs) => ever_one_flow_api::step::Started::Done(outputs),
            _ => ever_one_flow_api::step::Started::Running {
                handle: json!({ "key": input.key }),
                poll_after: Duration::from_secs(1),
            },
        })
    }

    async fn poll(&self, _cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let key = key_of(handle)?;
        if self.fake.waiting(key)
            && let Some(seen) = self.at.holds(key).await?
        {
            self.settle(key, seen)?;
        }
        self.fake
            .poll(key)
            .ok_or_else(|| StepFault::Permanent(format!("no fake work for {key}")))
    }

    async fn cancel(&self, cx: &dyn StepEnv, handle: &Value) -> Result<(), StepFault> {
        let key = key_of(handle)?;
        if self.fake.cancel(cx.workspace(), key) {
            self.at.undo(key).await?;
        }
        Ok(())
    }
}

fn event_filter() -> Value {
    json!({ "type": "object", "description": "Event fields that must be equal (text values).",
            "additionalProperties": { "type": "string", "maxLength": 200 } })
}

/// The fake event trigger: `fake.event` on topic `flows-fake:<workspace>`.
pub(crate) const EVENT_KIND: TriggerKindSpec = TriggerKindSpec {
    sentence: "When a fake event arrives",
    filter: event_filter,
    fields: &[
        Output {
            name: "name",
            kind: ValueKind::String,
            description: "The event's name, as the script sent it.",
        },
        Output {
            name: "subject",
            kind: ValueKind::Object,
            description: "What the event is about (`kind`, `id`).",
        },
        Output {
            name: "bucket",
            kind: ValueKind::String,
            description: "Events with the same bucket within the debounce start one run.",
        },
    ],
    source: TriggerSource::Event { types: &[EVENT] },
    holdable: true,
    fallback: true,
    ..TriggerKindSpec::new(EVENT, OWNER, "A fake event")
};

/// Matches a fake event against a filter: every filter field equal to the event's.
pub(crate) struct FakeMatch;

impl TriggerMatch for FakeMatch {
    fn matches(&self, filter: &Value, event: &Event) -> Option<Fired> {
        let data = event.data.as_object()?;
        for (key, wanted) in filter.as_object().into_iter().flatten() {
            if data.get(key) != Some(wanted) {
                return None;
            }
        }
        let mut fields = Map::new();
        for name in ["name", "subject", "bucket"] {
            if let Some(value) = data.get(name) {
                fields.insert(name.into(), value.clone());
            }
        }
        Some(Fired {
            subject: data
                .get("subject")
                .and_then(|s| serde_json::from_value::<Subject>(s.clone()).ok()),
            bucket: data
                .get("bucket")
                .and_then(Value::as_str)
                .map_or_else(|| event.id.to_string(), str::to_owned),
            fields,
        })
    }
}

/// The scripted hold provider over [`Fake`].
pub(crate) struct FakeHold(pub(crate) Fake);

#[async_trait]
impl HoldProvider for FakeHold {
    fn id(&self) -> &'static str {
        OWNER
    }

    async fn held(
        &self,
        workspace: WorkspaceId,
        subject: &Subject,
        at: OffsetDateTime,
    ) -> Option<Hold> {
        self.0.held(workspace, subject, at)
    }
}
