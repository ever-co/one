//! Runs on the program engine (spec 082 / H61), on real Postgres with the fake clock and
//! crash injection (`ProgramHarness`): scenario 1's success and failure paths (A-H61-2), a crash at
//! every label and point runs no step twice (A-H61-3), cancel reaches the running step's work
//! (A-H61-4), the run half of A-H61-6, edges, retries, `if`, `approve`, `run_workflow` and replay.
//! Skips without `DATABASE_URL`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    reason = "a test: a failed assertion is the failure"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Clock as _, Event, OneError, WorkspaceId};
use ever_one_deploy_api::workload::{SecretAddress, SecretPiece};
use ever_one_flow_api::step::{OnRule, Output, ValueKind};
use ever_one_flow_api::testing::{ScriptedHold, ScriptedTrigger};
use ever_one_flow_api::trigger::{Fired, TriggerKindSpec, TriggerMatch, TriggerSource};
use ever_one_flow_api::{
    Follow, Lookup, Polled, Runner, Started, StepEnv, StepFault, StepInput, StepKindSpec, StepRun,
    Target,
};
use ever_one_plugin_api::{Action, ActionContext, Plugin as _};
use ever_one_plugin_flows::FlowsPlugin;
use ever_one_plugin_flows::harness::Fixture;
use ever_one_programs::harness::ProgramHarness;
use ever_one_programs::{
    CANCEL, Flow, Point, Program, ProgramId, Request, SignalSpec, Spec, StartOptions, Starter,
    Status, StepCx, StepResult,
};
use ever_one_secrets_api::SecretValue;
use ever_one_secrets_api::config::{
    ResolveConfig, ResolveRequest, ResolvedConfig, ResolvedVar, SecretsPage, Source,
};
use ever_one_secrets_api::redact::Budget;
use serde_json::{Map, Value, json};

#[derive(Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one switch per scripted behaviour of the kind"
)]
struct Rec {
    effects: BTreeMap<String, usize>,
    inputs: Vec<(String, Value)>,
    cancels: Vec<String>,
    polls: BTreeMap<String, u32>,
    done: BTreeSet<String>,
    failing: BTreeSet<String>,
    fail_times: u32,
    retryable: bool,
    slow: u32,
    idempotent: bool,
    /// Publish a `notify.requested` on every start (as `notify` does), counted by key.
    emits: bool,
    emitted: BTreeMap<String, usize>,
    /// How many cancels fail (for now) before one goes through.
    cancel_fails: u32,
    /// Ask to be looked at again in 1000 hours.
    long_poll: bool,
    /// Every call of `start`, whatever it did.
    starts: usize,
    /// How many starts answer a handle without reaching the work (the request was lost).
    lost_starts: u32,
    /// The kind cannot look its work up by key.
    blind: bool,
    /// Every cancel is refused for good.
    cancel_refuses: bool,
    /// How many looks after a cancel find the work still winding down (as a followed program
    /// compensating).
    winds_down: u32,
    /// How long each start waits before it does anything (past a short budget, the engine drops
    /// it first).
    stall: Duration,
    /// How many polls wait two minutes before they do anything (past a short budget, the engine
    /// drops each first).
    stalled_polls: u32,
}

/// A step kind's code that records what it was asked, by idempotency key.
struct Recording {
    rec: Mutex<Rec>,
    outputs: Map<String, Value>,
}

impl Recording {
    fn new(outputs: Value) -> Arc<Self> {
        Arc::new(Self {
            rec: Mutex::new(Rec {
                idempotent: true,
                retryable: true,
                ..Rec::default()
            }),
            outputs: outputs.as_object().cloned().unwrap_or_default(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Rec> {
        self.rec.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn script(&self, fail_times: u32, retryable: bool, slow: u32) {
        let mut rec = self.lock();
        rec.fail_times = fail_times;
        rec.retryable = retryable;
        rec.slow = slow;
    }

    fn sloppy(&self) {
        self.lock().idempotent = false;
    }

    fn emitting(&self) {
        self.lock().emits = true;
    }

    fn cancel_fails(&self, times: u32) {
        self.lock().cancel_fails = times;
    }

    fn long_poll(&self) {
        self.lock().long_poll = true;
    }

    fn start_calls(&self) -> usize {
        self.lock().starts
    }

    fn lose_starts(&self, times: u32) {
        self.lock().lost_starts = times;
    }

    fn blind(&self) {
        self.lock().blind = true;
    }

    fn cancel_refuses(&self) {
        self.lock().cancel_refuses = true;
    }

    fn winds_down(&self, looks: u32) {
        self.lock().winds_down = looks;
    }

    fn stall(&self, by: Duration) {
        self.lock().stall = by;
    }

    fn stall_polls(&self, times: u32) {
        self.lock().stalled_polls = times;
    }

    fn emitted(&self, key: &str) -> usize {
        self.lock().emitted.get(key).copied().unwrap_or(0)
    }

    fn effects(&self) -> BTreeMap<String, usize> {
        self.lock().effects.clone()
    }

    fn total(&self) -> usize {
        self.lock().effects.values().sum()
    }

    fn inputs(&self) -> Vec<(String, Value)> {
        self.lock().inputs.clone()
    }

    fn cancels(&self) -> Vec<String> {
        self.lock().cancels.clone()
    }

    fn end(&self, rec: &Rec, key: &str) -> Polled {
        if rec.failing.contains(key) {
            Polled::Failed {
                reason: "scripted failure".into(),
                retryable: rec.retryable,
            }
        } else {
            Polled::Done(self.outputs.clone())
        }
    }
}

#[async_trait]
impl StepRun for Recording {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let stall = self.lock().stall;
        if !stall.is_zero() {
            self.lock().starts += 1;
            // Past the step's budget, the engine drops this start before it wakes.
            tokio::time::sleep(stall).await;
            return Err(StepFault::Transient("scripted: the start stalled".into()));
        }
        cx.log(&format!("start {}", input.key));
        let mut rec = self.lock();
        rec.starts += 1;
        if rec.lost_starts > 0 {
            rec.lost_starts -= 1;
            return Ok(Started::Running {
                handle: json!({ "key": input.key }),
                poll_after: Duration::from_secs(1),
            });
        }
        if rec.emits {
            // Every start publishes: the engine keeps only what its step commits.
            cx.emit(
                "notify.requested",
                json!({ "request_key": input.key, "title": "told" }),
            );
            *rec.emitted.entry(input.key.clone()).or_default() += 1;
        }
        let seen = rec.effects.contains_key(&input.key);
        if seen && rec.idempotent {
            if rec.done.contains(&input.key) {
                return match self.end(&rec, &input.key) {
                    Polled::Done(o) => Ok(Started::Done(o)),
                    _ => Err(StepFault::Permanent("scripted failure".into())),
                };
            }
            return Ok(Started::Running {
                handle: json!({ "key": input.key }),
                poll_after: Duration::from_secs(1),
            });
        }
        *rec.effects.entry(input.key.clone()).or_default() += 1;
        rec.inputs.push((input.key.clone(), input.with.clone()));
        if rec.fail_times > 0 {
            rec.fail_times -= 1;
            rec.failing.insert(input.key.clone());
        }
        if rec.slow > 0 {
            return Ok(Started::Running {
                handle: json!({ "key": input.key }),
                poll_after: Duration::from_secs(1),
            });
        }
        rec.done.insert(input.key.clone());
        match self.end(&rec, &input.key) {
            Polled::Done(o) => Ok(Started::Done(o)),
            _ if rec.retryable => Err(StepFault::Transient("scripted failure".into())),
            _ => Err(StepFault::Permanent("scripted failure".into())),
        }
    }

    async fn poll(&self, _cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let stalls = {
            let mut rec = self.lock();
            let stalls = rec.stalled_polls > 0;
            rec.stalled_polls = rec.stalled_polls.saturating_sub(1);
            stalls
        };
        if stalls {
            // Past the step's budget, the engine drops this poll before it wakes.
            tokio::time::sleep(Duration::from_mins(2)).await;
            return Err(StepFault::Transient("scripted: the poll stalled".into()));
        }
        let key = handle["key"].as_str().unwrap_or_default().to_owned();
        let mut rec = self.lock();
        if rec.done.contains(&key) {
            return Ok(self.end(&rec, &key));
        }
        let slow = rec.slow;
        let polls = rec.polls.entry(key.clone()).or_default();
        *polls += 1;
        if *polls >= slow {
            rec.done.insert(key.clone());
            return Ok(self.end(&rec, &key));
        }
        Ok(Polled::Running {
            poll_after: if rec.long_poll {
                Duration::from_hours(1000)
            } else {
                Duration::from_secs(1)
            },
        })
    }

    async fn lookup(&self, _cx: &dyn StepEnv, input: &StepInput) -> Result<Lookup, StepFault> {
        let rec = self.lock();
        if rec.blind {
            return Ok(Lookup::Unknown);
        }
        // An emitting kind's work is the event its step commits (as `notify`'s): a start whose
        // transaction was lost told nobody.
        if rec.emits || !rec.effects.contains_key(&input.key) {
            return Ok(Lookup::None);
        }
        if rec.done.contains(&input.key) {
            return Ok(match self.end(&rec, &input.key) {
                Polled::Done(outputs) => Lookup::Done(outputs),
                _ => Lookup::None,
            });
        }
        Ok(Lookup::Running(json!({ "key": input.key })))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, handle: &Value) -> Result<(), StepFault> {
        let key = handle["key"].as_str().unwrap_or_default().to_owned();
        let mut rec = self.lock();
        if rec.cancel_refuses {
            return Err(StepFault::Permanent(
                "scripted: the work cannot be stopped".into(),
            ));
        }
        if rec.cancel_fails > 0 {
            rec.cancel_fails -= 1;
            return Err(StepFault::Transient("scripted cancel failure".into()));
        }
        if !rec.done.contains(&key) {
            rec.cancels.push(key.clone());
            rec.done.insert(key);
        }
        Ok(())
    }

    async fn stopped(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<bool, StepFault> {
        let mut rec = self.lock();
        if rec.winds_down > 0 {
            rec.winds_down -= 1;
            return Ok(false);
        }
        Ok(true)
    }
}

const ADDRESS: &[Output] = &[Output {
    name: "address",
    kind: ValueKind::String,
    description: "",
}];

struct Kinds {
    backup: Arc<Recording>,
    deploy: Arc<Recording>,
    check: Arc<Recording>,
    rollback: Arc<Recording>,
    notify: Arc<Recording>,
}

async fn setup() -> Option<(ProgramHarness, Fixture, Kinds)> {
    setup_with(|_| {}).await
}

/// [`setup`], with the fixture adjusted before its program is registered.
async fn setup_with(adjust: impl FnOnce(&mut Fixture)) -> Option<(ProgramHarness, Fixture, Kinds)> {
    let h = ProgramHarness::new().await.unwrap()?;
    let mut f = Fixture::new(&h).await.unwrap();
    adjust(&mut f);
    let asked = time::OffsetDateTime::now_utc();
    let database: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(h.pool())
        .await
        .unwrap();
    let answered = time::OffsetDateTime::now_utc();
    let ahead: time::Duration = database - (asked + (answered - asked) / 2_i32);
    DATABASE_AHEAD_NS.store(
        i64::try_from(ahead.whole_nanoseconds()).unwrap_or(0),
        Ordering::Relaxed,
    );
    f.register(&h).unwrap();
    let kinds = Kinds {
        backup: Recording::new(json!({})),
        deploy: Recording::new(json!({ "address": "https://app.example.org" })),
        check: Recording::new(json!({})),
        rollback: Recording::new(json!({})),
        notify: Recording::new(json!({})),
    };
    for (id, run, on, outputs) in [
        ("backup", &kinds.backup, true, &[][..]),
        ("deploy", &kinds.deploy, true, ADDRESS),
        ("check", &kinds.check, false, &[][..]),
        ("rollback", &kinds.rollback, true, &[][..]),
        ("notify", &kinds.notify, false, &[][..]),
    ] {
        let spec = StepKindSpec {
            on: if on {
                OnRule::Resource(&[])
            } else {
                OnRule::None
            },
            outputs,
            permission: "test:run",
            cancellable: true,
            ..StepKindSpec::new(id, "test", id)
        };
        assert!(f.steps().register(spec, Runner::Code(run.clone())).taken());
    }
    Some((h, f, kinds))
}

/// Scenario 1: back up, deploy, check; on a failed check roll back code and data and tell.
fn scenario() -> Value {
    json!({
        "schema": "ever-flow/v1",
        "name": "Deploy main safely",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": {
            "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" } },
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } },
            "check": { "kind": "check", "with": { "url": "{{steps.deploy.address}}" } },
            "undo": { "kind": "rollback", "on": { "resource": "{{inputs.app}}" }, "with": { "data": true } },
            "tell": { "kind": "notify", "with": { "title": "Rolled back" } }
        },
        "edges": [
            { "from": "backup", "to": "deploy", "when": "success" },
            { "from": "deploy", "to": "check", "when": "success" },
            { "from": "check", "to": "undo", "when": "failure" },
            { "from": "undo", "to": "tell", "when": "always" }
        ]
    })
}

fn statuses(view: &Value) -> BTreeMap<String, String> {
    view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["step"].as_str().unwrap().to_owned(),
                s["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Runs a test whose filters have `limit` seconds to be built: with two, and, when that fails, once
/// more with sixty. A machine that stands still for two seconds withholds a line by itself. Code
/// that withholds it, or keeps it, when it should not does so with both.
async fn with_a_longer_limit<F: Future<Output = ()> + 'static>(test: impl Fn(u64) -> F) {
    let short = tokio::task::LocalSet::new();
    let first = short
        .run_until(async { tokio::task::spawn_local(test(2)).await })
        .await;
    if first.is_err() {
        test(60).await;
    }
}

async fn finish(h: &ProgramHarness) {
    for _ in 0..50 {
        if h.run_until_idle().await.unwrap() == 0 {
            return;
        }
    }
}

/// A-H61-2, success path: every step of the main path runs once; the failure branch is skipped.
#[tokio::test]
async fn scenario_one_succeeds() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let wf = f.save(&owner, &scenario()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    let steps = statuses(&view);
    for step in ["backup", "deploy", "check"] {
        assert_eq!(steps[step], "succeeded", "{step}: {view}");
    }
    assert_eq!(steps["undo"], "skipped");
    assert_eq!(steps["tell"], "skipped");
    assert_eq!(kinds.rollback.total(), 0);
    // The check read the deploy's output through its placeholder.
    assert_eq!(kinds.check.inputs()[0].1["url"], "https://app.example.org");
    // What a step logged is the run's log, by step.
    let logs = f.logs(&run).await.unwrap();
    let lines: Vec<(&str, &str)> = logs["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["step"].as_str().unwrap(), l["line"].as_str().unwrap()))
        .collect();
    let deploy = format!("start {run}:deploy:1");
    assert!(lines.contains(&("deploy", deploy.as_str())), "{lines:?}");
    assert!(
        lines.iter().all(|(step, _)| *step != "undo"),
        "a skipped step logs nothing"
    );
}

/// A-H61-2, failure path: the check fails, the rollback (with data) and one notification run, and
/// the run ends failed and handled.
#[tokio::test]
async fn scenario_one_fails_handled_with_one_rollback_and_one_notification() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.check.script(1, false, 0);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &scenario()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(view["handled"], true);
    let steps = statuses(&view);
    assert_eq!(steps["check"], "failed");
    assert_eq!(steps["undo"], "succeeded");
    assert_eq!(steps["tell"], "succeeded");
    assert_eq!(kinds.rollback.total(), 1);
    assert_eq!(kinds.rollback.inputs()[0].1["data"], true);
    assert_eq!(kinds.notify.total(), 1);
}

/// A failure no edge handles ends the run: the rest is skipped, `handled` is false.
#[tokio::test]
async fn an_unhandled_failure_ends_the_run() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(1, false, 0);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &scenario()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed");
    assert_eq!(view["handled"], false);
    let steps = statuses(&view);
    for step in ["check", "undo", "tell"] {
        assert_eq!(steps[step], "skipped", "{step}");
    }
    assert_eq!(kinds.check.total(), 0);
}

/// Retries with back-off: two retryable failures, then success, each attempt after its wait.
#[tokio::test]
async fn a_retryable_failure_is_tried_again_after_its_back_off() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(2, true, 0);
    let mut doc = scenario();
    doc["steps"]["deploy"]["retry"] = json!({ "attempts": 3, "backoff": "10s" });
    let owner = f.owner_principal();
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        kinds.deploy.total(),
        1,
        "the second attempt waits for its back-off"
    );
    h.advance(Duration::from_secs(10));
    finish(&h).await;
    assert_eq!(kinds.deploy.total(), 2);
    h.advance(Duration::from_secs(19));
    finish(&h).await;
    assert_eq!(kinds.deploy.total(), 2, "the third waits twice as long");
    h.advance(Duration::from_secs(1));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(kinds.deploy.total(), 3, "three attempts, three keys");
}

/// An `if` runs exactly one branch (control: the other input takes the other branch).
#[tokio::test]
async fn an_if_runs_exactly_one_branch() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Branch",
        "inputs": { "mode": { "type": "enum", "values": ["safe", "fast"], "required": true },
                    "app": { "type": "resource", "required": true } },
        "steps": {
            "gate": { "kind": "if", "with": { "condition": { "left": "{{inputs.mode}}", "op": "eq", "right": "safe" } } },
            "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" } },
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } }
        },
        "edges": [
            { "from": "gate", "to": "backup", "when": "true" },
            { "from": "gate", "to": "deploy", "when": "false" }
        ]
    });
    let owner = f.owner_principal();
    let wf = f.save(&owner, &doc).await.unwrap();
    let (safe, _) = f
        .run(&owner, &wf, &json!({ "mode": "safe", "app": "res_a" }))
        .await
        .unwrap();
    finish(&h).await;
    let steps = statuses(&f.view(&safe).await.unwrap());
    assert_eq!(
        (steps["backup"].as_str(), steps["deploy"].as_str()),
        ("succeeded", "skipped")
    );
    let (fast, _) = f
        .run(&owner, &wf, &json!({ "mode": "fast", "app": "res_a" }))
        .await
        .unwrap();
    finish(&h).await;
    let steps = statuses(&f.view(&fast).await.unwrap());
    assert_eq!(
        (steps["backup"].as_str(), steps["deploy"].as_str()),
        ("skipped", "succeeded")
    );
    assert_eq!((kinds.backup.total(), kinds.deploy.total()), (1, 1));
}

/// A-H61-3: a crash at every label and every point ends at the same result with one effect per
/// step key; control: a kind that ignores its key shows the duplicate.
#[tokio::test]
async fn a_crash_anywhere_runs_no_step_twice() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    // The deploy takes polls, so `poll` is crossed too.
    kinds.deploy.script(0, true, 1);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &scenario()).await.unwrap();
    let mut h = h;
    for label in ["start", "next", "call", "poll", "settle", "finish"] {
        for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
            let (run, program) = f
                .run(&owner, &wf, &json!({ "app": "res_app" }))
                .await
                .unwrap();
            h.crash_at(label, point);
            finish(&h).await;
            h = h.restart();
            finish(&h).await;
            h.advance(Duration::from_secs(2));
            finish(&h).await;
            let id = ProgramId::parse(&program).unwrap();
            assert_eq!(
                h.status(&id).await.unwrap(),
                Status::Succeeded,
                "{label} {point:?}"
            );
            let view = f.view(&run).await.unwrap();
            assert_eq!(view["status"], "succeeded", "{label} {point:?}: {view}");
        }
    }
    // The `cancel` label too, at every point of the boundary that runs it: the run ends
    // canceled and its running deploy is cancelled once. The engine switches to `cancel` inside
    // the boundary the signal wakes, and its hooks name the label that boundary began at (the
    // deploy's `poll`) except before the commit, which names the label that ran.
    kinds.deploy.script(0, true, 100);
    for (label, point) in [
        ("poll", Point::BeforeStep),
        ("cancel", Point::BeforeCommit),
        ("poll", Point::AfterCommit),
    ] {
        let (run, program) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        let hits = h.crashes().hits().len();
        f.cancel(&owner, &run).await.unwrap();
        h.crash_at(label, point);
        finish(&h).await;
        assert_eq!(
            h.crashes().hits().len(),
            hits + 1,
            "the cancel boundary crashed at {label} {point:?}"
        );
        h = h.restart();
        finish(&h).await;
        let id = ProgramId::parse(&program).unwrap();
        assert_eq!(
            h.status(&id).await.unwrap(),
            Status::Canceled,
            "cancel at {label} {point:?}"
        );
        let view = f.view(&run).await.unwrap();
        assert_eq!(
            view["status"], "canceled",
            "cancel at {label} {point:?}: {view}"
        );
        let key = format!("{run}:deploy:1");
        assert_eq!(
            kinds.deploy.cancels().iter().filter(|k| **k == key).count(),
            1,
            "cancel at {label} {point:?}"
        );
    }
    assert_eq!(h.crashes().hits().len(), 21, "every armed crash happened");
    for kind in [&kinds.backup, &kinds.deploy, &kinds.check] {
        assert!(
            kind.effects().values().all(|n| *n == 1),
            "{:?}",
            kind.effects()
        );
    }
    assert_eq!(
        (
            kinds.backup.total(),
            kinds.deploy.total(),
            kinds.check.total()
        ),
        (21, 21, 18),
        "one per run"
    );
    // Control: a kind that makes an effect per start whatever its key shows the re-sent start.
    kinds.backup.sloppy();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    h.crash_at("call", Point::BeforeCommit);
    finish(&h).await;
    let h = h.restart();
    finish(&h).await;
    h.advance(Duration::from_secs(2));
    finish(&h).await;
    let key = format!("{run}:backup:1");
    assert_eq!(kinds.backup.effects()[&key], 2, "the duplicate is detected");
}

/// A-H61-4: cancelling while the deploy runs reaches its work once (control: cancelling a
/// finished run reaches nothing).
#[tokio::test]
async fn cancel_reaches_the_running_step() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 100);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &scenario()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "running");
    f.cancel(&owner, &run).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(kinds.deploy.cancels(), [format!("{run}:deploy:1")]);
    // Control: a finished run's cancel reaches nothing.
    kinds.deploy.script(0, true, 0);
    let (done, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&done).await.unwrap()["status"], "succeeded");
    let answer = f.cancel(&owner, &done).await.unwrap();
    assert_eq!(answer["canceled"], false);
    assert_eq!(kinds.deploy.cancels().len(), 1);
}

/// A-H61-6, run half: a saver demoted since saving makes the next run `refused` and pauses the
/// workflow (control: before the demotion it runs).
#[tokio::test]
async fn a_demoted_savers_next_run_is_refused_and_the_workflow_pauses() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let admin = f.member("admin").await.unwrap();
    let saver = Fixture::person(admin);
    let wf = f.save(&saver, &scenario()).await.unwrap();
    let (first, _) = f
        .run(&saver, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&first).await.unwrap()["status"], "succeeded");
    f.set_role(admin, "member").await.unwrap();
    let before = kinds.backup.total();
    let owner = f.owner_principal();
    let (second, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&second).await.unwrap();
    assert_eq!(view["status"], "refused", "{view}");
    assert_eq!(kinds.backup.total(), before, "nothing ran");
    let (state, reason) = f.workflow_state(&wf).await.unwrap();
    assert_eq!(state, "paused");
    assert_eq!(reason.as_deref(), Some("saver_lost_access"));
}

/// `approve` with `not_saver`: the saver's approval is refused, another approver's is taken.
#[tokio::test]
async fn an_approval_not_by_the_saver() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Approved deploy",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": {
            "ok": { "kind": "approve", "with": { "not_saver": true, "plan_text": "deploy main" } },
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } }
        },
        "edges": [{ "from": "ok", "to": "deploy", "when": "success" }]
    });
    let owner = f.owner_principal();
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "waiting");
    // Refused for being the saver, not for any other reason.
    let refused = f.approve(&owner, &run, "ok", true).await.unwrap_err();
    assert!(
        matches!(&refused, OneError::Forbidden(why) if why.contains("other than the workflow's saver")),
        "{refused:?}"
    );
    let other = Fixture::person(f.member("admin").await.unwrap());
    f.approve(&other, &run, "ok", true).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(kinds.deploy.total(), 1);
}

/// `run_workflow` runs a child run; a fourth level of nesting is refused at save.
#[tokio::test]
async fn run_workflow_runs_a_child_and_nesting_stops_at_three() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let leaf = json!({
        "schema": "ever-flow/v1", "name": "Leaf",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } } }
    });
    let mut below = f.save(&owner, &leaf).await.unwrap();
    let parent = |child: &str, name: &str| {
        json!({
            "schema": "ever-flow/v1", "name": name,
            "steps": { "child": { "kind": "run_workflow", "with": { "workflow": child, "inputs": { "app": "res_app" } } } }
        })
    };
    let one = f.save(&owner, &parent(&below, "One")).await.unwrap();
    let (run, _) = f.run(&owner, &one, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(kinds.deploy.total(), 1, "the child deployed");
    // Three levels save; a fourth is refused.
    below = one;
    for name in ["Two", "Three"] {
        below = f.save(&owner, &parent(&below, name)).await.unwrap();
    }
    let refused = f.save(&owner, &parent(&below, "Four")).await.unwrap_err();
    assert!(refused.to_string().contains("limits.depth"), "{refused}");
    // It counts the levels it found, and says "at least" (the walk stops past the limit).
    assert!(
        refused.to_string().contains("nests at least 4"),
        "{refused}"
    );
}

/// Replay from the failed step reruns it with the same inputs and the earlier outputs; `latest`
/// is refused when an earlier step changed (control: unchanged steps accept it).
#[tokio::test]
async fn replay_from_the_failed_step() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.check.script(1, false, 0);
    let mut doc = scenario();
    doc["edges"] = json!([
        { "from": "backup", "to": "deploy", "when": "success" },
        { "from": "deploy", "to": "check", "when": "success" }
    ]);
    doc["steps"].as_object_mut().unwrap().remove("undo");
    doc["steps"].as_object_mut().unwrap().remove("tell");
    let owner = f.owner_principal();
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "failed");
    let (backups, deploys) = (kinds.backup.total(), kinds.deploy.total());

    // A changed earlier step refuses `latest`.
    let mut changed = doc.clone();
    changed["steps"]["deploy"]["with"] = json!({});
    changed["steps"]["deploy"]["timeout"] = json!("5m");
    f.save_version(&owner, &wf, &changed).await.unwrap();
    let refused = f.replay(&owner, &run, None, true).await.unwrap_err();
    assert!(
        refused.to_string().contains("replay_version_mismatch"),
        "{refused}"
    );
    // Control: only the failed step changed in the latest version, so `latest` is accepted.
    let mut only_check = doc.clone();
    only_check["steps"]["check"]["timeout"] = json!("5m");
    f.save_version(&owner, &wf, &only_check).await.unwrap();
    let replayed = f.replay(&owner, &run, None, true).await.unwrap();
    assert_eq!(replayed["from"], "check");
    finish(&h).await;
    let again = replayed["run"].as_str().unwrap();
    let view = f.view(again).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(view["replay_of"], json!(run));
    assert_eq!(
        (kinds.backup.total(), kinds.deploy.total()),
        (backups, deploys),
        "copied, not rerun"
    );
    let checks = kinds.check.inputs();
    assert_eq!(checks.len(), 2);
    assert_eq!(
        checks[1].1["url"], "https://app.example.org",
        "the earlier output"
    );
}

/// An event a step publishes goes out with the step's commit: once, whatever the crash (control:
/// crashed before its commit, the kind published twice and one went out).
#[tokio::test]
async fn a_steps_event_goes_out_once_whatever_the_crash() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.notify.emitting();
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Tell",
        "steps": { "tell": { "kind": "notify" } }
    });
    let owner = f.owner_principal();
    let wf = f.save(&owner, &doc).await.unwrap();
    let mut h = h;
    for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
        let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
        h.crash_at("call", point);
        finish(&h).await;
        h = h.restart();
        finish(&h).await;
        assert_eq!(
            f.view(&run).await.unwrap()["status"],
            "succeeded",
            "{point:?}"
        );
        let key = format!("{run}:tell:1");
        let published: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM one_outbox WHERE event_type = 'notify.requested' AND data->>'request_key' = $1",
        )
        .bind(&key)
        .fetch_one(h.pool())
        .await
        .unwrap();
        assert_eq!(published, 1, "{point:?}");
        let started = if point == Point::BeforeCommit { 2 } else { 1 };
        assert_eq!(kinds.notify.emitted(&key), started, "{point:?}");
    }
}

/// How many `kind` events the outbox holds for the run `run`.
async fn events(h: &ProgramHarness, kind: &str, run: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM one_outbox WHERE event_type = $1 AND data->>'id' = $2")
        .bind(kind)
        .bind(run)
        .fetch_one(h.pool())
        .await
        .unwrap()
}

/// A workflow that waits for an approval for up to 7 days and skips a run while one runs.
fn slow_approval() -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Slow approval",
        "settings": { "concurrency": "skip_while_running", "timeout": "7d" },
        "steps": { "ok": { "kind": "approve", "timeout": "7d", "with": { "plan_text": "go" } } }
    })
}

/// The engine's hard deadline fails the program while it waits for an approval. The `fail`
/// label closes the run `failed` with the reason and one event; a cancel answers
/// `canceled: false`; the `skip_while_running` workflow runs again (control: before the deadline a
/// second start is refused `already_running`).
#[tokio::test]
async fn a_hard_deadline_closes_the_run_and_frees_the_workflow() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let wf = f.save(&owner, &slow_approval()).await.unwrap();
    let (run, program) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "waiting");
    let busy = f.run(&owner, &wf, &json!({})).await.unwrap_err();
    assert!(busy.to_string().contains("already_running"), "{busy}");
    // Past the engine's 8-day hard deadline before the worker looks again.
    h.advance(Duration::from_hours(24 * 9));
    finish(&h).await;
    let id = ProgramId::parse(&program).unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Failed);
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        view["reason"]
            .as_str()
            .is_some_and(|r| r.contains("deadline")),
        "{view}"
    );
    assert_eq!(events(&h, "flows.run.failed", &run).await, 1);
    assert_eq!(f.cancel(&owner, &run).await.unwrap()["canceled"], false);
    f.run(&owner, &wf, &json!({}))
        .await
        .expect("the workflow runs again");
}

/// A step's permanent error (the pinned version no longer reads) fails the program; the run
/// closes `failed` with the reason, once.
#[tokio::test]
async fn a_permanent_step_error_closes_the_run() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let wf = f.save(&owner, &slow_approval()).await.unwrap();
    let (run, program) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "waiting");
    sqlx::query(
        "UPDATE p_flows.versions SET document = '{\"broken\": true}' WHERE workflow_id = $1",
    )
    .bind(&wf)
    .execute(h.pool())
    .await
    .unwrap();
    h.advance(Duration::from_hours(24 * 7 + 1));
    finish(&h).await;
    let id = ProgramId::parse(&program).unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Failed);
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        view["reason"]
            .as_str()
            .is_some_and(|r| r.contains("does not read")),
        "{view}"
    );
    assert_eq!(events(&h, "flows.run.failed", &run).await, 1);
}

/// A step that keeps failing transiently uses up the engine's tries; the run closes `failed`
/// with one event and its step attempt is closed (control: the step before it succeeded). The
/// deploy's work had ended under the attempt's key though its transaction never committed, so the
/// attempt is closed as it ended, with no second deploy.
#[tokio::test]
async fn transient_failures_used_up_close_the_run() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    // Every log write of the deploy fails: its `call` never commits.
    sqlx::raw_sql(
        "CREATE FUNCTION p_flows.test_refuse_logs() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.step = 'deploy' THEN RAISE EXCEPTION 'refused by the test'; END IF;
               RETURN NEW; END $$;
         CREATE TRIGGER test_refuse_logs BEFORE INSERT ON p_flows.run_logs
            FOR EACH ROW EXECUTE FUNCTION p_flows.test_refuse_logs();",
    )
    .execute(h.pool())
    .await
    .unwrap();
    let owner = f.owner_principal();
    let wf = f.save(&owner, &scenario()).await.unwrap();
    let (run, program) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..20 {
        finish(&h).await;
        h.advance(Duration::from_mins(6));
    }
    let id = ProgramId::parse(&program).unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Failed);
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let steps = statuses(&view);
    assert_eq!(steps["backup"], "succeeded");
    assert_eq!(steps["deploy"], "succeeded", "{view}");
    let deploy = view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "deploy")
        .unwrap();
    assert_eq!(
        deploy["outputs"]["address"], "https://app.example.org",
        "{view}"
    );
    assert_eq!(kinds.deploy.total(), 1, "one deploy");
    assert!(kinds.deploy.cancels().is_empty());
    assert_eq!(events(&h, "flows.run.failed", &run).await, 1);
}

/// A leaf workflow with one deploy (`None`), or a parent that runs `leaf`.
fn leaf_and_parent(leaf: Option<&str>) -> Value {
    leaf.map_or_else(
        || {
            json!({
                "schema": "ever-flow/v1", "name": "Leaf",
                "inputs": { "app": { "type": "resource", "required": true } },
                "steps": { "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } } }
            })
        },
        |leaf| {
            json!({
                "schema": "ever-flow/v1", "name": "Parent",
                "steps": { "child": { "kind": "run_workflow", "with": { "workflow": leaf, "inputs": { "app": "res_app" } } } }
            })
        },
    )
}

/// A parent cancelled while its child run is still queued (behind another run of the child's
/// workflow) closes the child run `canceled` with one event; the run ahead of it is untouched.
/// A queued run cancelled by hand gets its `flows.run.canceled` event, once.
#[tokio::test]
async fn a_queued_child_ends_with_its_parent() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 100);
    let owner = f.owner_principal();
    let leaf = f.save(&owner, &leaf_and_parent(None)).await.unwrap();
    let parent = f.save(&owner, &leaf_and_parent(Some(&leaf))).await.unwrap();
    let (ahead, _) = f
        .run(&owner, &leaf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&ahead).await.unwrap()["status"], "running");
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    let child: String = sqlx::query_scalar("SELECT id FROM p_flows.runs WHERE parent_run = $1")
        .bind(&run)
        .fetch_one(h.pool())
        .await
        .unwrap();
    assert_eq!(f.view(&child).await.unwrap()["status"], "queued");
    f.cancel(&owner, &run).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "canceled");
    let view = f.view(&child).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(events(&h, "flows.run.canceled", &child).await, 1);
    assert_eq!(f.view(&ahead).await.unwrap()["status"], "running");

    // A queued run cancelled by hand.
    let (queued, _) = f
        .run(&owner, &leaf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&queued).await.unwrap()["status"], "queued");
    f.cancel(&owner, &queued).await.unwrap();
    assert_eq!(f.view(&queued).await.unwrap()["status"], "canceled");
    assert_eq!(events(&h, "flows.run.canceled", &queued).await, 1);
}

/// The secret value of the resource `res_app` (what a deploy on it could read).
const RESOURCE_SECRET: &str = "res-app-db-password-7f3k9q";
/// The secret value the workspace keeps at its own level.
const TEAM_SECRET: &str = "team-level-token-2m8x4w";

/// How the fake configuration resolver answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Secrets {
    Reads,
    /// The configuration does not resolve (a required variable has no value).
    Broken,
    /// The backend cannot be reached.
    Down,
    /// The resource has a second secret its backend refuses for good; the first still reads.
    OneLost,
    /// The workspace keeps a thousand secret values (two pages).
    Many,
}

/// The most values a page of the fake resolver holds, whatever is asked.
const FAKE_PAGE: usize = 500;

/// The value of the `n`th of the thousand workspace values (`BULK_<n>`, [`Secrets::Many`]).
fn bulk(n: usize) -> String {
    format!("bulk-value-{n:04}-9t5r")
}

/// A configuration resolver that knows one resource's secret and one workspace secret, and the
/// workspace secrets a step created since. Its generation moves with each change, as the secrets
/// plugin's does.
struct FakeSecrets {
    mode: Mutex<Secrets>,
    created: Mutex<Vec<(String, String)>>,
    generation: std::sync::atomic::AtomicI64,
    /// Secrets set on `res_app` since (beside `DB_PASSWORD`).
    added: Mutex<Vec<(String, String)>>,
    /// The next page read says it began (the first) and waits to be let go (the second).
    held: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// Old values of workspace secrets set again, and when: read back from a time on, as
    /// the secrets plugin's retired records are.
    retired: Mutex<Vec<(String, String, time::OffsetDateTime)>>,
    /// How many pages of retired values were read (none while no run goes).
    retired_reads: std::sync::atomic::AtomicUsize,
    /// How many times `res_app`'s configuration was resolved.
    resolves: std::sync::atomic::AtomicUsize,
    /// The next resolve says it began (the first) and waits to be let go (the second), with what
    /// it read before it waited.
    held_resolve: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// It cannot tell its generation (the trait's default), as a resolver may not.
    untold: std::sync::atomic::AtomicBool,
}

impl FakeSecrets {
    fn new() -> Self {
        Self {
            mode: Mutex::new(Secrets::Reads),
            created: Mutex::new(Vec::new()),
            generation: std::sync::atomic::AtomicI64::new(0),
            added: Mutex::new(Vec::new()),
            held: Mutex::new(None),
            retired: Mutex::new(Vec::new()),
            retired_reads: std::sync::atomic::AtomicUsize::new(0),
            resolves: std::sync::atomic::AtomicUsize::new(0),
            held_resolve: Mutex::new(None),
            untold: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Holds the next resolve once it has read `res_app`'s configuration: it notifies the first,
    /// then waits for the second, and answers what it read before it waited.
    fn hold_next_resolve(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let began = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self
            .held_resolve
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((began.clone(), release.clone()));
        (began, release)
    }

    /// How many times `res_app`'s configuration was resolved.
    fn resolves(&self) -> usize {
        self.resolves.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// From now on it cannot tell its generation.
    fn without_generation(&self) {
        self.untold
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// A secret set on `res_app` (the generation moves, as the secrets plugin's does).
    fn add_resource_secret(&self, name: &str, value: &str) {
        self.added
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name.to_owned(), value.to_owned()));
        self.moved();
    }

    /// Holds the next page read: it notifies the first when it begins, then waits for the second.
    fn hold_next_page(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let began = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((began.clone(), release.clone()));
        (began, release)
    }

    fn added(&self) -> Vec<(String, String)> {
        self.added
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, mode: Secrets) {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner) = mode;
        self.moved();
    }

    fn moved(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn mode(&self) -> Secrets {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A workspace secret a step just created.
    fn create(&self, name: &str, value: &str) {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name.to_owned(), value.to_owned()));
        self.moved();
    }

    /// A workspace secret set again to `value`: its old value is no secret's any more (the fake
    /// reads back no retired value, as when no run is going).
    fn replace(&self, name: &str, value: &str) {
        let mut created = self.created.lock().unwrap_or_else(PoisonError::into_inner);
        created.retain(|(was, _)| was != name);
        created.push((name.to_owned(), value.to_owned()));
        drop(created);
        self.moved();
    }

    fn down() -> OneError {
        OneError::Upstream {
            service: "secrets".into(),
            message: "unreachable".into(),
        }
    }

    fn var(name: &str) -> ResolvedVar {
        ResolvedVar {
            name: name.into(),
            value: None,
            secret: vec![SecretPiece::Secret(SecretAddress {
                backend: "ever".into(),
                address: format!("slot/{name}"),
                version: None,
            })],
            source: Source {
                scope: "resource".into(),
                environment_name: None,
                variable_id: None,
                kind: None,
                via: Vec::new(),
            },
        }
    }
}

#[async_trait]
impl ResolveConfig for FakeSecrets {
    async fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedConfig, OneError> {
        match self.mode() {
            Secrets::Broken => return Err(OneError::invalid("`DB_URL` is required")),
            Secrets::Down => return Err(Self::down()),
            Secrets::Reads | Secrets::OneLost | Secrets::Many => {}
        }
        if request.resource_id != "res_app" {
            return Err(OneError::not_found("no such resource"));
        }
        let mut env = vec![Self::var("DB_PASSWORD")];
        if self.mode() == Secrets::OneLost {
            env.insert(0, Self::var("LOST_KEY"));
        }
        env.extend(self.added().iter().map(|(name, _)| Self::var(name)));
        self.resolves
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let held = self
            .held_resolve
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((began, release)) = held {
            began.notify_one();
            release.notified().await;
        }
        Ok(ResolvedConfig {
            env,
            files: Vec::new(),
            config_hash: String::new(),
        })
    }

    async fn materialize(
        &self,
        _workspace: WorkspaceId,
        pieces: &[SecretPiece],
    ) -> Result<SecretValue, OneError> {
        if matches!(pieces, [SecretPiece::Secret(a)] if a.address == "slot/LOST_KEY") {
            return Err(OneError::NotConfigured(
                "the `gone` secrets backend is not configured here".into(),
            ));
        }
        if let [SecretPiece::Secret(a)] = pieces
            && let Some((_, value)) = self
                .added()
                .into_iter()
                .find(|(name, _)| a.address.strip_prefix("slot/") == Some(name.as_str()))
        {
            return Ok(SecretValue::new(value));
        }
        Ok(SecretValue::new(RESOURCE_SECRET))
    }

    async fn workspace_secrets_page(
        &self,
        _workspace: WorkspaceId,
        after: Option<&str>,
        size: usize,
    ) -> Result<SecretsPage, OneError> {
        let held = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((began, release)) = held {
            began.notify_one();
            release.notified().await;
        }
        if self.mode() == Secrets::Down {
            return Err(Self::down());
        }
        let mut values = vec![("TEAM_TOKEN".to_owned(), TEAM_SECRET.to_owned())];
        if self.mode() == Secrets::Many {
            values.extend((0..999).map(|n| (format!("BULK_{n:04}"), bulk(n))));
        }
        values.extend(
            self.created
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        values.sort();
        let rest: Vec<(String, String)> = values
            .into_iter()
            .filter(|(name, _)| after.is_none_or(|after| name.as_str() > after))
            .collect();
        let size = size.clamp(1, FAKE_PAGE);
        let next = (rest.len() > size).then(|| rest[size - 1].0.clone());
        Ok(SecretsPage {
            values: rest
                .into_iter()
                .take(size)
                .map(|(name, value)| (name, SecretValue::new(value)))
                .collect(),
            unread: Vec::new(),
            next,
        })
    }

    async fn retired_secrets_page(
        &self,
        _workspace: WorkspaceId,
        since: time::OffsetDateTime,
        _after: Option<&str>,
        _size: usize,
    ) -> Result<SecretsPage, OneError> {
        self.retired_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(SecretsPage {
            values: self
                .retired
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(_, _, at)| *at >= since)
                .map(|(name, value, _)| (name.clone(), SecretValue::new(value.as_str())))
                .collect(),
            unread: Vec::new(),
            next: None,
        })
    }

    async fn workspace_secrets_generation(
        &self,
        _workspace: WorkspaceId,
    ) -> Result<Option<i64>, OneError> {
        if self.mode() == Secrets::Down {
            return Err(Self::down());
        }
        if self.untold.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(Some(
            self.generation.load(std::sync::atomic::Ordering::Relaxed),
        ))
    }
}

/// A step kind that logs what it read when it starts and on each poll (on a resource: the
/// resource's secret and the workspace's; on nothing: the workspace's), with a plain word, and
/// ends on its second poll (the first follows its start at once).
struct Talker {
    starts: Mutex<usize>,
    polls: Mutex<BTreeMap<String, u32>>,
    cancels: Mutex<usize>,
    /// What else it says from now on: on a resource, then on nothing.
    also: Mutex<(String, String)>,
    /// The poll it ends on (the second, unless a test says otherwise).
    ends_after: Mutex<u32>,
}

#[async_trait]
impl StepRun for Talker {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        *self.starts.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        cx.log(&format!(
            "start plain-word {} {}",
            self.read(input.on.is_some()),
            input.key
        ));
        Ok(Started::Running {
            handle: json!({ "key": input.key, "on": input.on.is_some() }),
            poll_after: Duration::from_secs(1),
        })
    }

    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let on = handle["on"].as_bool().unwrap_or_default();
        cx.log(&format!("poll plain-word {}", self.read(on)));
        let key = handle["key"].as_str().unwrap_or_default().to_owned();
        let mut polls = self.polls.lock().unwrap_or_else(PoisonError::into_inner);
        let n = polls.entry(key).or_default();
        *n += 1;
        if *n
            < *self
                .ends_after
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        {
            return Ok(Polled::Running {
                poll_after: Duration::from_secs(1),
            });
        }
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        *self.cancels.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Ok(())
    }
}

impl Talker {
    /// What the step read: on a resource, its secret and the workspace's; else the workspace's;
    /// and what else it was told to say.
    fn read(&self, on: bool) -> String {
        let also = self.also.lock().unwrap_or_else(PoisonError::into_inner);
        if on {
            format!("{RESOURCE_SECRET} {TEAM_SECRET} {}", also.0)
        } else {
            format!("{TEAM_SECRET} {}", also.1)
        }
    }

    /// From now on it also says `on` on a resource and `free` on nothing.
    fn also(&self, on: &str, free: &str) {
        *self.also.lock().unwrap_or_else(PoisonError::into_inner) =
            (on.to_owned(), free.to_owned());
    }

    /// From now on a step ends on its `n`th poll.
    fn ends_after(&self, n: u32) {
        *self
            .ends_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = n;
    }
}

/// Registers `talk` (on a resource) and `talk_free` (on nothing) and installs the fake resolver.
fn talkers(f: &Fixture) -> (Arc<Talker>, Arc<FakeSecrets>) {
    let talker = Arc::new(Talker {
        starts: Mutex::new(0),
        polls: Mutex::new(BTreeMap::new()),
        cancels: Mutex::new(0),
        also: Mutex::new((String::new(), String::new())),
        ends_after: Mutex::new(2),
    });
    for (id, on) in [("talk", OnRule::Resource(&[])), ("talk_free", OnRule::None)] {
        let spec = StepKindSpec {
            on,
            ..StepKindSpec::new(id, "test", id)
        };
        assert!(
            f.steps()
                .register(spec, Runner::Code(talker.clone()))
                .taken()
        );
    }
    let secrets = Arc::new(FakeSecrets::new());
    f.config().install(secrets.clone()).unwrap();
    (talker, secrets)
}

fn talking() -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Talk",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": {
            "on_app": { "kind": "talk", "on": { "resource": "{{inputs.app}}" } },
            "free": { "kind": "talk_free" }
        },
        "edges": [{ "from": "on_app", "to": "free", "when": "success" }]
    })
}

/// Every log line of `run`, as `(step, line)`.
async fn lines(f: &Fixture, run: &str) -> Vec<(String, String)> {
    f.logs(run).await.unwrap()["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["step"].as_str().unwrap().to_owned(),
                l["line"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// What a step logs while it is polled is redacted with the secrets of its resolved target
/// (not the document's placeholder), and a step on no resource has the workspace's own secrets
/// redacted (control: the plain word in the same lines is kept).
#[tokio::test]
async fn a_steps_logs_are_redacted_while_polled_and_without_a_resource() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..4 {
        finish(&h).await;
        // Each poll reads its secrets afresh, as after a restart.
        f.forget_log_filters();
        h.advance(Duration::from_secs(2));
    }
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let lines = lines(&f, &run).await;
    let polled: Vec<&String> = lines
        .iter()
        .filter(|(step, line)| step == "on_app" && line.starts_with("poll"))
        .map(|(_, line)| line)
        .collect();
    assert_eq!(polled.len(), 2, "{lines:?}");
    for line in polled {
        assert!(!line.contains(RESOURCE_SECRET), "poll: {line}");
    }
    assert!(lines.iter().any(|(step, _)| step == "free"), "{lines:?}");
    for (step, line) in &lines {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
        assert!(line.contains("plain-word"), "control: {line}");
    }
}

/// Secret values that cannot be read never leave lines in plain text. A configuration that
/// does not resolve withholds the lines of the step on it and of every step after it
/// (the step on no resource after it could print what the other handed on: its lines go through
/// the run's filter, which knows that resource; a step before it keeps its lines,
/// `one_broken_resource_withholds_only_the_steps_that_may_hold_its_values`); so does an
/// unreachable backend, and the steps start and run to their end meanwhile (control: once
/// the values read, the lines are kept, redacted).
#[tokio::test]
async fn a_steps_logs_fail_closed_when_its_secrets_do_not_read() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();

    secrets.set(Secrets::Broken);
    let (broken, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..4 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    let kept = lines(&f, &broken).await;
    assert!(kept.iter().any(|(step, _)| step == "on_app"), "{kept:?}");
    assert!(kept.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in &kept {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
        assert!(line.starts_with("[log lines withheld"), "{step}: {line}");
    }

    secrets.set(Secrets::Down);
    let before = *talker.starts.lock().unwrap();
    let (down, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..6 {
        finish(&h).await;
        h.advance(Duration::from_secs(10));
    }
    assert_eq!(f.view(&down).await.unwrap()["status"], "succeeded");
    assert_eq!(
        *talker.starts.lock().unwrap(),
        before + 2,
        "both steps started while their secrets did not read"
    );
    let kept = lines(&f, &down).await;
    assert!(!kept.is_empty());
    for (step, line) in &kept {
        assert!(line.starts_with("[log lines withheld"), "{step}: {line}");
    }
    secrets.set(Secrets::Reads);
    let (reads, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..6 {
        finish(&h).await;
        h.advance(Duration::from_secs(10));
    }
    assert_eq!(f.view(&reads).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &reads).await;
    assert!(!kept.is_empty());
    for (step, line) in &kept {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
        assert!(line.contains("plain-word"), "control: {line}");
    }
}

/// A secrets backend that goes down while a step runs never stops the step: each poll
/// meanwhile keeps a withheld marker in place of its lines, and the step runs to its end, its
/// work never cancelled (control: the poll before the outage kept its lines, redacted).
#[tokio::test]
async fn a_secrets_outage_never_stops_running_work() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let mut doc = talking();
    doc["steps"].as_object_mut().unwrap().remove("free");
    doc["edges"] = json!([]);
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(*talker.starts.lock().unwrap(), 1);
    secrets.set(Secrets::Down);
    f.forget_log_filters();
    for _ in 0..40 {
        h.advance(Duration::from_mins(1));
        finish(&h).await;
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(
        *talker.cancels.lock().unwrap(),
        0,
        "its work was never cancelled"
    );
    let kept = lines(&f, &run).await;
    let (withheld, before): (Vec<_>, Vec<_>) = kept
        .iter()
        .partition(|(_, l)| l.starts_with("[log lines withheld"));
    assert!(
        !withheld.is_empty(),
        "the polls during the outage: {kept:?}"
    );
    assert!(!before.is_empty(), "control: {kept:?}");
    for (_, line) in &before {
        assert!(
            !line.contains(RESOURCE_SECRET)
                && !line.contains(TEAM_SECRET)
                && line.contains("plain-word"),
            "control: {line}"
        );
    }
}

/// A workspace value set while a run runs ([`a_lost_secret_is_skipped_and_a_thousand_workspace_values_are_hidden`]).
const LATE_SECRET: &str = "late-token-6w1z3c";

/// One secret value that does not read for good is left out and the lines are still
/// kept, redacted of the rest (control: the plain word is kept). A workspace with a
/// thousand secret values (two pages) has every one hidden, with no limit: the step on a resource
/// prints one its resource does not inherit and the step on no resource another, from the other
/// page; neither is kept, and the plain words are (never a withheld marker). The values are read
/// once, the redactor every later filter of the run shares (two pages). Control: a value set while
/// a run runs moves the generation, so the lines after it hide it too (read again, two pages).
#[tokio::test]
async fn a_lost_secret_is_skipped_and_a_thousand_workspace_values_are_hidden() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    secrets.set(Secrets::OneLost);
    let (lost, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..6 {
        finish(&h).await;
        h.advance(Duration::from_secs(10));
    }
    assert_eq!(f.view(&lost).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &lost).await;
    assert!(kept.iter().any(|(step, _)| step == "on_app"), "{kept:?}");
    for (step, line) in &kept {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
        assert!(line.contains("plain-word"), "{step}: {line}");
    }

    secrets.set(Secrets::Many);
    f.forget_log_filters();
    // `BULK_0003` is on the first page, `BULK_0998` on the second.
    talker.also(&bulk(3), &bulk(998));
    let pages = f.workspace_pages();
    let (many, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..6 {
        finish(&h).await;
        h.advance(Duration::from_secs(10));
    }
    assert_eq!(f.view(&many).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &many).await;
    for step in ["on_app", "free"] {
        assert!(kept.iter().any(|(s, _)| s == step), "{step}: {kept:?}");
    }
    let shown = |kept: &[(String, String)], values: &[&str]| {
        for (step, line) in kept {
            for value in values {
                assert!(!line.contains(value), "{step}: {value} shown: {line}");
            }
            assert!(
                line.contains("plain-word") && !line.starts_with("[log lines withheld"),
                "{step}: {line}"
            );
        }
    };
    shown(&kept, &[TEAM_SECRET, RESOURCE_SECRET, &bulk(3), &bulk(998)]);
    // Two pages of values, and one of the values retired since the run began (none here): a
    // build while a run runs reads those too.
    assert_eq!(
        f.workspace_pages() - pages,
        3,
        "read once, two pages and the retired ones, then shared"
    );

    // Control: a value set while the run runs is hidden from the lines after it.
    let (late, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let pages = f.workspace_pages();
    secrets.create("LATE_TOKEN", LATE_SECRET);
    talker.also(LATE_SECRET, LATE_SECRET);
    for _ in 0..6 {
        h.advance(Duration::from_secs(10));
        finish(&h).await;
    }
    assert_eq!(f.view(&late).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &late).await;
    assert!(
        kept.iter().any(|(_, line)| line.starts_with("poll")),
        "lines after the change: {kept:?}"
    );
    shown(&kept, &[TEAM_SECRET, RESOURCE_SECRET, LATE_SECRET]);
    // 1,001 values now: three pages of at most 500, and the retired ones, read once.
    assert_eq!(
        f.workspace_pages() - pages,
        4,
        "read again once after the change"
    );
}

/// Two filters of one workspace asked at once, the second after the
/// first's build began, share that build. Both read the same generation, so the second is served
/// the redactor the first built (one page read in all), not a build of its own. Control: once the
/// generation moves, the next use builds again.
#[tokio::test]
async fn a_burst_builds_a_workspaces_redactor_once() {
    let Some((_h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    let (began, release) = secrets.hold_next_page();
    let asked = Arc::new(tokio::sync::Notify::new());
    let pages = f.workspace_pages();
    let (first, second, ()) = tokio::join!(
        f.workspace_redactor(),
        async {
            began.notified().await;
            asked.notify_one();
            f.workspace_redactor().await
        },
        async {
            asked.notified().await;
            // The second has read the generation and waits for the first's build.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            release.notify_one();
        }
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(f.workspace_pages() - pages, 1, "one build for both");
    // Control: a value created since moves the generation; the next use builds again.
    secrets.create("LATER_TOKEN", LATE_SECRET);
    f.workspace_redactor().await.unwrap();
    assert_eq!(f.workspace_pages() - pages, 2, "built again once");
}

/// A secret set on `res_app` while a step on it runs.
const ADDED_SECRET: &str = "added-api-key-4h7j2p";

/// A secret set on a resource while a step on it runs is hidden from
/// the step's next polls. The resources' part of a filter is kept under the workspace's
/// generation, which the set moves, so the next poll reads them again; it was kept a minute
/// whatever changed. Controls: the resource's earlier secret and the workspace's stay hidden, the
/// plain words are kept, and the step was polled more than once after the set.
#[tokio::test]
async fn a_resource_secret_set_while_a_step_runs_is_hidden_from_its_next_polls() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    talker.ends_after(4);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let started = lines(&f, &run).await;
    assert!(
        started
            .iter()
            .any(|(step, line)| step == "on_app" && line.starts_with("start")),
        "{started:?}"
    );
    secrets.add_resource_secret("API_KEY", ADDED_SECRET);
    talker.also(ADDED_SECRET, "");
    for _ in 0..10 {
        h.advance(Duration::from_secs(1));
        finish(&h).await;
    }
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &run).await;
    let polled = kept
        .iter()
        .filter(|(step, line)| step == "on_app" && line.starts_with("poll"))
        .count();
    assert!(polled >= 3, "{kept:?}");
    for (step, line) in &kept {
        for value in [ADDED_SECRET, RESOURCE_SECRET, TEAM_SECRET] {
            assert!(!line.contains(value), "{step}: {value} shown: {line}");
        }
        assert!(
            line.contains("plain-word") && !line.starts_with("[log lines withheld"),
            "{step}: {line}"
        );
    }
}

/// A resource whose configuration does not resolve withholds only
/// what may hold its values, the lines of the step on it and of the steps after it, which may read
/// what it handed on (a step's placeholders name earlier steps only). A step before it keeps its
/// lines, redacted of the workspace's values; before, every step of the run kept the marker.
/// Controls: the step on it and the one after it keep the withheld marker only.
#[tokio::test]
async fn one_broken_resource_withholds_only_the_steps_that_may_hold_its_values() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    secrets.set(Secrets::Broken);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Before and after",
                "inputs": { "app": { "type": "resource", "required": true } },
                "steps": {
                    "before": { "kind": "talk_free" },
                    "on_app": { "kind": "talk", "on": { "resource": "{{inputs.app}}" } },
                    "after": { "kind": "talk_free" }
                },
                "edges": [{ "from": "before", "to": "on_app", "when": "success" },
                          { "from": "on_app", "to": "after", "when": "success" }]
            }),
        )
        .await
        .unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..8 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &run).await;
    for step in ["before", "on_app", "after"] {
        assert!(kept.iter().any(|(s, _)| s == step), "{step}: {kept:?}");
    }
    for (step, line) in &kept {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
        if step == "before" {
            assert!(line.contains("plain-word"), "{step}: {line}");
        } else {
            assert!(line.starts_with("[log lines withheld"), "{step}: {line}");
        }
    }
}

/// Only resource targets narrow a broken filter. A broken
/// resource's values may reach a step through a target that is not a resource (a node, an
/// environment or a project that holds it), so a step related to one stays withheld. A step on a
/// node beside the step on the broken resource keeps the withheld marker; before, it was filtered
/// with the values that read and showed the broken resource's value. Control: the step before
/// both keeps its lines, redacted.
#[tokio::test]
async fn a_step_on_a_node_stays_withheld_while_a_resource_is_broken() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let spec = StepKindSpec {
        on: OnRule::Node,
        ..StepKindSpec::new("talk_node", "test", "talk_node")
    };
    assert!(f.steps().register(spec, Runner::Code(talker)).taken());
    secrets.set(Secrets::Broken);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "On a node",
                "inputs": { "app": { "type": "resource", "required": true } },
                "steps": {
                    "before": { "kind": "talk_free" },
                    "on_app": { "kind": "talk", "on": { "resource": "{{inputs.app}}" } },
                    "on_node": { "kind": "talk_node", "on": { "node": "nod_app" } }
                },
                "edges": [{ "from": "before", "to": "on_app", "when": "success" },
                          { "from": "before", "to": "on_node", "when": "success" }]
            }),
        )
        .await
        .unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..8 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &run).await;
    for step in ["before", "on_app", "on_node"] {
        assert!(kept.iter().any(|(s, _)| s == step), "{step}: {kept:?}");
    }
    for (step, line) in &kept {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
        if step == "before" {
            assert!(line.contains("plain-word"), "{step}: {line}");
        } else {
            assert!(line.starts_with("[log lines withheld"), "{step}: {line}");
        }
    }
}

/// Every version of `workflow` made a document that no longer reads.
async fn break_versions(h: &ProgramHarness, workflow: &str) {
    sqlx::query(
        "UPDATE p_flows.versions SET document = '{\"broken\": true}' WHERE workflow_id = $1",
    )
    .bind(workflow)
    .execute(h.pool())
    .await
    .unwrap();
}

/// Once a run's version no longer reads, its trigger fields
/// are shown as they were filtered when the run was recorded, through every step's target that
/// the fields fill; a row from before that copy was stored withholds them, since the targets its
/// attempts recorded miss every step that never started. A triggered run whose field holds
/// `res_app`'s secret ends with the step on `res_app` never started (it runs only when the first
/// fails); its version is then broken: the view shows the field with the secret hidden, and
/// withholds it once the stored copy is gone. Controls: while the
/// version reads, the field is shown with the secret hidden and the plain word kept; a reason the
/// engine keeps for a run whose step on `res_app` started is still filtered with the targets its
/// attempts recorded, the plain word kept; and withheld when an
/// attempt never recorded its target (a row from before attempts kept it).
#[tokio::test]
async fn a_run_whose_version_no_longer_reads_shows_its_recorded_fields() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, _secrets) = talkers(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Undo on the app",
                "triggers": [{ "kind": "test.pushed" }],
                "steps": {
                    "first": { "kind": "talk_free" },
                    "undo": { "kind": "talk", "on": { "resource": "res_app" } }
                },
                "edges": [{ "from": "first", "to": "undo", "when": "failure" }]
            }),
        )
        .await
        .unwrap();
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let (run, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    for _ in 0..4 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    let shown = view["trigger"]["fields"]["app"]
        .as_str()
        .unwrap_or_default();
    assert!(
        shown.contains("plain-word") && !shown.contains(RESOURCE_SECRET),
        "{view}"
    );
    break_versions(&h, &wf).await;
    // An ended run's targets are kept a minute: as a new process, read them again.
    f.forget_log_filters();
    let view = f.view(&run).await.unwrap();
    let shown = view["trigger"]["fields"]["app"]
        .as_str()
        .unwrap_or_default();
    assert!(
        shown.contains("plain-word") && !shown.contains(RESOURCE_SECRET),
        "{view}"
    );
    // A row from before the copy was stored: withheld.
    sqlx::query("UPDATE p_flows.runs SET shown_trigger = NULL WHERE id = $1")
        .bind(&run)
        .execute(h.pool())
        .await
        .unwrap();
    f.forget_log_filters();
    let view = f.view(&run).await.unwrap();
    assert!(view["trigger"]["fields"]["_withheld"].is_string(), "{view}");
    assert!(!view.to_string().contains(RESOURCE_SECRET), "{view}");
    // Controls: a reason the engine keeps, through the targets the run's attempts recorded; and
    // for a run whose attempt never recorded its target (a row from before the migration).
    talker.ends_after(100);
    let mut ended = Vec::new();
    for name in ["Pushed on the app", "Pushed on the app, an older row"] {
        let going = f
            .save(
                &owner,
                &json!({
                    "schema": "ever-flow/v1", "name": name,
                    "triggers": [{ "kind": "test.pushed" }],
                    "steps": { "on_app": { "kind": "talk", "on": { "resource": "res_app" } } }
                }),
            )
            .await
            .unwrap();
        let (run, program) = f.fire(&going, "test.pushed", &field).await.unwrap();
        ended.push((going, run, program));
    }
    for _ in 0..2 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    for (going, run, program) in &ended {
        assert_eq!(f.view(run).await.unwrap()["status"], "running");
        break_versions(&h, going).await;
        sqlx::query("UPDATE one_program SET status = 'failed', last_error = $2 WHERE id = $1")
            .bind(program)
            .bind(format!("gave up: plain-word {RESOURCE_SECRET}"))
            .execute(h.pool())
            .await
            .unwrap();
    }
    let [(_, recorded, _), (_, older, _)] = &ended[..] else {
        panic!("two runs");
    };
    sqlx::query("UPDATE p_flows.run_steps SET target = NULL WHERE run_id = $1")
        .bind(older)
        .execute(h.pool())
        .await
        .unwrap();
    f.forget_log_filters();
    let view = f.view(recorded).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let reason = view["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("plain-word") && !reason.contains(RESOURCE_SECRET),
        "{view}"
    );
    assert!(!view.to_string().contains(RESOURCE_SECRET), "{view}");
    let view = f.view(older).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(!view.to_string().contains(RESOURCE_SECRET), "{view}");
    assert!(
        !view["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("plain-word"),
        "{view}"
    );
}

/// The copy of a run's trigger filtered as it was recorded cannot know a resource that only
/// a step's outputs name, so it is never shown alone. A triggered run of `pick` then `act_on`
/// (acting on the resource `pick` answers), its field holding that resource's secret, ends; its
/// version is then broken: the field is withheld. Control: while the version
/// reads, the field is shown with the secret hidden and the plain word kept (the filter as it
/// stands fills `act`'s target from `pick`'s outputs).
#[tokio::test]
async fn a_recorded_copy_missing_a_target_an_output_fills_is_never_shown_alone() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    picked_kinds(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let mut doc = picked_flow();
    doc["triggers"] = json!([{ "kind": "test.pushed" }]);
    let wf = f.save(&owner, &doc).await.unwrap();
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let (run, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    for _ in 0..6 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    let shown = view["trigger"]["fields"]["app"]
        .as_str()
        .unwrap_or_default();
    assert!(
        shown.contains("plain-word") && !shown.contains(RESOURCE_SECRET),
        "control: {view}"
    );
    break_versions(&h, &wf).await;
    f.forget_log_filters();
    let view = f.view(&run).await.unwrap();
    assert!(!view.to_string().contains(RESOURCE_SECRET), "{view}");
    assert!(view["trigger"]["fields"]["_withheld"].is_string(), "{view}");
}

/// Once a run's version no longer reads, the copy of its trigger
/// filtered as the run was recorded is filtered again with the workspace's values as they stand
/// and the targets its attempts recorded, never shown alone while those read. A triggered run
/// whose field holds `res_app`'s secret and a plain value ends (the step on `res_app` never
/// starts); its version is then broken and the plain value made a workspace secret: the view
/// hides it (before: the copy alone, the value shown). Controls: the plain word is kept, and the
/// secret of `res_app`, which no attempt recorded, stays hidden by the copy.
#[tokio::test]
async fn a_value_made_a_secret_since_is_hidden_once_the_version_no_longer_reads() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Undo on the app",
                "triggers": [{ "kind": "test.pushed" }],
                "steps": {
                    "first": { "kind": "talk_free" },
                    "undo": { "kind": "talk", "on": { "resource": "res_app" } }
                },
                "edges": [{ "from": "first", "to": "undo", "when": "failure" }]
            }),
        )
        .await
        .unwrap();
    let later = "made-a-secret-later-4v8n2c";
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET} {later}") });
    let (run, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    for _ in 0..4 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    break_versions(&h, &wf).await;
    secrets.create("MADE_LATER", later);
    f.forget_log_filters();
    let view = f.view(&run).await.unwrap();
    let shown = view["trigger"]["fields"]["app"]
        .as_str()
        .unwrap_or_default();
    assert!(!shown.contains(later), "{view}");
    assert!(
        shown.contains("plain-word") && !view.to_string().contains(RESOURCE_SECRET),
        "{view}"
    );
}

/// A private key block, printed line by line: its BEGIN line and first body line as the step
/// starts, the rest at its poll.
const KEY_START: &[&str] = &[
    "plain-before",
    "-----BEGIN PRIVATE KEY-----",
    "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7-body-one",
];
const KEY_POLL: &[&str] = &[
    "Zm9vYmFyYmF6cXV4cXV1eGNvcmdlZ3JhdWx0-body-two",
    "-----END PRIVATE KEY-----",
    "plain-after",
];
/// A certificate printed the same way: no private key (a control).
const CERT_START: &[&str] = &[
    "plain-before",
    "-----BEGIN CERTIFICATE-----",
    "MIIDdzCCAl-cert-body-one",
];
const CERT_POLL: &[&str] = &[
    "Zm9vYmFy-cert-body-two",
    "-----END CERTIFICATE-----",
    "plain-after",
];

/// Logs `start` as it starts and `poll` at its first poll, then ends.
struct Printer {
    start: &'static [&'static str],
    poll: &'static [&'static str],
}

#[async_trait]
impl StepRun for Printer {
    async fn start(&self, cx: &dyn StepEnv, _input: &StepInput) -> Result<Started, StepFault> {
        for line in self.start {
            cx.log(line);
        }
        Ok(Started::Running {
            handle: json!({}),
            poll_after: Duration::from_secs(1),
        })
    }

    async fn poll(&self, cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        for line in self.poll {
            cx.log(line);
        }
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

/// A private key block that no secret
/// value holds (a step makes a key and prints it), printed line by line with its BEGIN line and
/// first body line as the step starts and the rest at its poll, read by another process: no body
/// line is kept, the block's marker stands for it, and the text after its END line is kept. Each
/// write notes how many of its lines went. Control: a certificate printed the
/// same way is kept, every line.
#[tokio::test]
async fn a_private_key_printed_across_writes_keeps_no_body_line() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    for (id, start, poll) in [
        ("print_key", KEY_START, KEY_POLL),
        ("print_cert", CERT_START, CERT_POLL),
    ] {
        let spec = StepKindSpec {
            on: OnRule::None,
            ..StepKindSpec::new(id, "test", id)
        };
        let printer = Arc::new(Printer { start, poll });
        assert!(f.steps().register(spec, Runner::Code(printer)).taken());
    }
    let owner = f.owner_principal();
    let mut kept = Vec::new();
    for kind in ["print_key", "print_cert"] {
        let doc = json!({
            "schema": "ever-flow/v1", "name": kind,
            "steps": { "print": { "kind": kind } }
        });
        let wf = f.save(&owner, &doc).await.unwrap();
        let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
        finish(&h).await;
        // The poll, as another process.
        f.forget_log_filters();
        for _ in 0..3 {
            h.advance(Duration::from_secs(2));
            finish(&h).await;
        }
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "succeeded", "{view}");
        let shown: Vec<String> = lines(&f, &run).await.into_iter().map(|(_, l)| l).collect();
        kept.push(shown);
    }
    let key = &kept[0];
    for body in [KEY_START[2], KEY_POLL[0]] {
        assert!(!key.iter().any(|l| l.contains(body)), "{key:?}");
    }
    assert_eq!(
        key,
        &[
            "plain-before",
            "[redacted:private-key]",
            "[1 line of a private key block dropped]",
            "[2 lines of a private key block dropped]",
            "plain-after"
        ],
        "the block's marker stands for it, and each write says what went"
    );
    let cert: Vec<&str> = CERT_START.iter().chain(CERT_POLL).copied().collect();
    assert_eq!(kept[1], cert, "control: a certificate is kept");
}

/// A value the `mint` step creates as it starts (a new workspace secret).
const MINTED: &str = "minted-token-5r2v8n";

/// A step kind that creates a workspace secret as it starts and logs it.
struct Minter(Arc<FakeSecrets>);

#[async_trait]
impl StepRun for Minter {
    async fn start(&self, cx: &dyn StepEnv, _input: &StepInput) -> Result<Started, StepFault> {
        self.0.create("NEW_TOKEN", MINTED);
        cx.log(&format!("created plain-word {MINTED}"));
        Ok(Started::Done(Map::new()))
    }

    async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

/// A secret value a step creates as it starts is hidden in what it logs: its lines are
/// redacted with the values read after it started (control: the plain word is kept).
#[tokio::test]
async fn a_secret_a_step_creates_is_hidden_in_its_own_lines() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    assert!(
        f.steps()
            .register(
                StepKindSpec::new("mint", "test", "mint"),
                Runner::Code(Arc::new(Minter(secrets)))
            )
            .taken()
    );
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({ "schema": "ever-flow/v1", "name": "Mint", "steps": { "mint": { "kind": "mint" } } }),
        )
        .await
        .unwrap();
    let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &run).await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(!kept[0].1.contains(MINTED), "{kept:?}");
    assert!(kept[0].1.contains("plain-word"), "control: {kept:?}");
}

/// A step kind on a resource whose errors quote what it read (the resource's secret and the
/// workspace's) with a plain word: as its start's error (`with.at: "start"`), as its followed
/// work's failure text (`"poll"`), or as a cancel that fails for now (`"cancel"`: the engine's own
/// error then quotes it).
struct Blurter {
    cancel_fails: Mutex<u32>,
}

impl Blurter {
    fn said() -> String {
        format!("plain-word {RESOURCE_SECRET} {TEAM_SECRET}")
    }

    fn cancel_fails(&self, times: u32) {
        *self
            .cancel_fails
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = times;
    }
}

#[async_trait]
impl StepRun for Blurter {
    async fn start(&self, _cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        if input.with["at"] == "start" {
            return Err(StepFault::Permanent(Self::said()));
        }
        Ok(Started::Running {
            handle: json!({ "at": input.with["at"] }),
            poll_after: Duration::from_secs(1),
        })
    }

    async fn poll(&self, _cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        if handle["at"] == "poll" {
            return Ok(Polled::Failed {
                reason: Self::said(),
                retryable: false,
            });
        }
        Ok(Polled::Running {
            poll_after: Duration::from_secs(1),
        })
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        let mut fails = self
            .cancel_fails
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *fails > 0 {
            *fails -= 1;
            return Err(StepFault::Transient(Self::said()));
        }
        Ok(())
    }
}

/// One `blurt` step on `{{inputs.app}}` that errs `at`, timing out after a minute.
fn blurting(name: &str, at: &str) -> Value {
    json!({
        "schema": "ever-flow/v1", "name": name,
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "say": { "kind": "blurt", "on": { "resource": "{{inputs.app}}" },
                            "with": { "at": at }, "timeout": "1m" } }
    })
}

/// What a kind's error, a followed work's failure text and the engine's own error quote is
/// kept redacted, on the attempt and as the run's reason: the secret values of the step's target
/// and of the workspace are hidden (control: the plain word in the same text is kept). A run whose
/// compensation gave up, closed as it is read, keeps its reason redacted too.
#[tokio::test]
async fn a_steps_error_and_a_runs_reason_are_kept_redacted() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    let blurter = Arc::new(Blurter {
        cancel_fails: Mutex::new(0),
    });
    let spec = StepKindSpec {
        on: OnRule::Resource(&[]),
        cancellable: true,
        ..StepKindSpec::new("blurt", "test", "blurt")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(blurter.clone()))
            .taken()
    );
    let owner = f.owner_principal();
    let clean = |text: &str| {
        !text.contains(RESOURCE_SECRET)
            && !text.contains(TEAM_SECRET)
            && text.contains("plain-word")
    };
    let app = json!({ "app": "res_app" });
    for at in ["start", "poll"] {
        let wf = f.save(&owner, &blurting(at, at)).await.unwrap();
        let (run, _) = f.run(&owner, &wf, &app).await.unwrap();
        for _ in 0..3 {
            finish(&h).await;
            h.advance(Duration::from_secs(2));
        }
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "failed", "{at}: {view}");
        let error = last_error(&view, "say");
        assert!(clean(&error), "{at}: {error}");
    }
    // The engine gives up on a cancel that keeps failing for now: its reason quotes the cancel's
    // error, on the run and on the attempt the `fail` label closes.
    blurter.cancel_fails(12);
    let wf = f.save(&owner, &blurting("cancel", "cancel")).await.unwrap();
    let (run, _) = f.run(&owner, &wf, &app).await.unwrap();
    for _ in 0..30 {
        finish(&h).await;
        h.advance(Duration::from_mins(6));
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let reason = view["reason"].as_str().unwrap_or_default().to_owned();
    assert!(clean(&reason), "{reason}");
    let error = last_error(&view, "say");
    assert!(clean(&error), "{error}");
    // Its compensation gives up too: the run is closed as it is read.
    blurter.cancel_fails(u32::MAX);
    let wf = f.save(&owner, &blurting("stuck", "cancel")).await.unwrap();
    let (run, program) = f.run(&owner, &wf, &app).await.unwrap();
    for _ in 0..60 {
        finish(&h).await;
        h.advance(Duration::from_mins(6));
    }
    let id = ProgramId::parse(&program).unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Failed);
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let reason = view["reason"].as_str().unwrap_or_default().to_owned();
    assert!(clean(&reason), "{reason}");
}

/// One slow step of `kind` that times out after a minute and may be tried twice.
fn timing_out(kind: &str) -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Times out",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "go": { "kind": kind, "on": { "resource": "{{inputs.app}}" }, "timeout": "1m",
                           "retry": { "attempts": 2, "backoff": "1s" } } }
    })
}

/// A step that timed out is tried again only once its work stopped. A kind that cannot be
/// cancelled fails without a second start; a cancel that fails for now is tried again before
/// another attempt starts (control: a cancellable kind is cancelled, then tried again).
#[tokio::test]
async fn a_timed_out_step_runs_again_only_once_its_work_stopped() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let blind = Recording::new(json!({}));
    blind.script(0, true, 1000);
    let spec = StepKindSpec {
        on: OnRule::Resource(&[]),
        permission: "test:run",
        cancellable: false,
        ..StepKindSpec::new("deploy_blind", "test", "deploy_blind")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(blind.clone()))
            .taken()
    );
    let owner = f.owner_principal();
    let wf = f.save(&owner, &timing_out("deploy_blind")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..5 {
        finish(&h).await;
        h.advance(Duration::from_secs(30));
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(blind.total(), 1, "no second start: {:?}", blind.effects());
    assert!(blind.cancels().is_empty());

    // Control: a cancellable kind whose first cancel fails for now.
    kinds.deploy.script(0, true, 1000);
    kinds.deploy.cancel_fails(1);
    let wf = f.save(&owner, &timing_out("deploy")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(61));
    finish(&h).await;
    let first = format!("{run}:go:1");
    assert_eq!(
        kinds.deploy.total(),
        1,
        "the cancel failed: nothing else starts"
    );
    // Within the second attempt's own minute.
    for _ in 0..3 {
        h.advance(Duration::from_secs(10));
        finish(&h).await;
    }
    assert_eq!(
        kinds.deploy.cancels(),
        [first],
        "cancelled once it could be"
    );
    assert_eq!(kinds.deploy.total(), 2, "then the second attempt ran");
}

/// A step that timed out is tried again only once its cancelled work has wound down, as an
/// action's followed program that is still compensating once its cancel is queued: the cancel is
/// sent once, and the second attempt starts only after the work reports it has stopped (control:
/// it then runs).
#[tokio::test]
async fn a_timed_out_step_runs_again_only_once_its_work_wound_down() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 1000);
    kinds.deploy.winds_down(3);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &timing_out("deploy")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(61));
    finish(&h).await;
    let first = format!("{run}:go:1");
    assert_eq!(kinds.deploy.cancels(), std::slice::from_ref(&first));
    for _ in 0..3 {
        h.advance(Duration::from_secs(10));
        finish(&h).await;
        assert_eq!(
            kinds.deploy.total(),
            1,
            "nothing else starts while the first attempt winds down"
        );
    }
    h.advance(Duration::from_secs(2));
    finish(&h).await;
    assert_eq!(kinds.deploy.total(), 2, "then the second attempt ran");
    assert_eq!(kinds.deploy.cancels(), [first], "cancelled once");
}

/// A step kind that lasts what its `with.for` says (as `wait` does), looked at when that is over.
/// It adds the span to the date as `wait` once did, so a span past any date panics in it: the
/// engine must refuse that before it starts.
struct Sleeper;

#[async_trait]
impl StepRun for Sleeper {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let span = input.with["for"]
            .as_str()
            .and_then(ever_one_flow_api::doc::parse_duration)
            .unwrap_or_default();
        let until = (cx.now() + span).unix_timestamp();
        Ok(Started::Running {
            handle: json!({ "until": until }),
            poll_after: span,
        })
    }

    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let left = handle["until"].as_i64().unwrap() - cx.now().unix_timestamp();
        if left <= 0 {
            Ok(Polled::Done(Map::new()))
        } else {
            Ok(Polled::Running {
                poll_after: Duration::from_secs(u64::try_from(left).unwrap()),
            })
        }
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

/// A step that lasts an hour (as `wait { for: "1h" }`) runs to its end: its default
/// timeout covers what it lasts (control: a timeout it names shorter than that is refused at
/// save).
#[tokio::test]
async fn a_step_that_lasts_longer_than_its_default_timeout_runs_to_its_end() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let spec = StepKindSpec {
        lasts: &["/for"],
        cancellable: true,
        ..StepKindSpec::new("pause", "test", "pause")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(Arc::new(Sleeper)))
            .taken()
    );
    let owner = f.owner_principal();
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Pause",
        "steps": { "hold": { "kind": "pause", "with": { "for": "1h" } } }
    });
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    // Looked at when the hour is over (its own wait), inside its timeout of 61 minutes.
    h.advance(Duration::from_mins(60));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    // Control: a timeout shorter than what it lasts is refused at save.
    let mut short = doc.clone();
    short["steps"]["hold"]["timeout"] = json!("10m");
    let refused = f.save(&owner, &short).await.unwrap_err();
    assert!(refused.to_string().contains("limits.timeout"), "{refused}");
}

/// A duration an input fills in sets the step's timeout. Two hours through an input run to
/// their end (control: an hour in, the step still runs); a span past any date, or past the kind's
/// longest, is refused before the kind starts, and the program ends normally.
#[tokio::test]
async fn a_duration_an_input_gives_sets_the_timeout_and_never_panics() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let spec = StepKindSpec {
        lasts: &["/for"],
        cancellable: true,
        max_timeout: Duration::from_hours(24 * 7),
        ..StepKindSpec::new("pause", "test", "pause")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(Arc::new(Sleeper)))
            .taken()
    );
    let owner = f.owner_principal();
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Pause for a while",
        "settings": { "timeout": "7d" },
        "inputs": { "d": { "type": "string", "required": true } },
        "steps": { "hold": { "kind": "pause", "with": { "for": "{{inputs.d}}" } } }
    });
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f.run(&owner, &wf, &json!({ "d": "2h" })).await.unwrap();
    finish(&h).await;
    h.advance(Duration::from_hours(1));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "running", "control, an hour in: {view}");
    h.advance(Duration::from_hours(1));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");

    for d in ["3000000d", "8d"] {
        let (run, program) = f.run(&owner, &wf, &json!({ "d": d })).await.unwrap();
        finish(&h).await;
        let id = ProgramId::parse(&program).unwrap();
        assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded, "{d}");
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "failed", "{d}: {view}");
        assert!(
            last_error(&view, "hold")
                .starts_with("limits.timeout: pause lasts at most 604800 seconds"),
            "{d}: {view}"
        );
    }
}

/// A kind that asks to be looked at again in 1000 hours is looked at again when its step's
/// timeout passes, and stopped (control: within its timeout it is still running).
#[tokio::test]
async fn a_long_poll_wakes_at_the_steps_timeout() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 1000);
    kinds.deploy.long_poll();
    let owner = f.owner_principal();
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Slow deploy",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" }, "timeout": "2m" } }
    });
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_mins(1));
    finish(&h).await;
    assert_eq!(
        f.view(&run).await.unwrap()["status"],
        "running",
        "control: within its timeout"
    );
    h.advance(Duration::from_mins(2));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(kinds.deploy.cancels(), [format!("{run}:deploy:1")]);
}

/// The error of the last attempt of `step` in a run's view.
fn last_error(view: &Value, step: &str) -> String {
    view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["step"] == step)
        .max_by_key(|s| s["attempt"].as_i64())
        .and_then(|s| s["error"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// An approval that may wait 7 days and a retry that backs off 6 hours both end at the
/// run's one-hour deadline, `deadline_exceeded` (control: before it, the approval waits).
#[tokio::test]
async fn an_approval_and_a_back_off_end_at_the_run_deadline() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let mut approval = slow_approval();
    approval["settings"] = json!({ "timeout": "1h" });
    let wf = f.save(&owner, &approval).await.unwrap();
    let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    h.advance(Duration::from_mins(59));
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "waiting", "control");
    h.advance(Duration::from_mins(2));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(last_error(&view, "ok"), "deadline_exceeded", "{view}");

    kinds.deploy.script(1, true, 0);
    let backing_off = json!({
        "schema": "ever-flow/v1", "name": "Backs off",
        "settings": { "timeout": "1h" },
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" },
                               "retry": { "attempts": 2, "backoff": "6h" } } }
    });
    let wf = f.save(&owner, &backing_off).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_mins(61));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(last_error(&view, "deploy"), "deadline_exceeded", "{view}");
    assert_eq!(
        kinds.deploy.total(),
        1,
        "no second attempt after the deadline"
    );
}

/// A back-off too long for any date (written past the save-time check) waits for the run's
/// deadline instead of overflowing: the program ends normally and the run fails
/// `deadline_exceeded`.
#[tokio::test]
async fn a_back_off_past_any_date_ends_at_the_run_deadline() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(1, true, 0);
    let owner = f.owner_principal();
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Backs off for ever",
        "settings": { "timeout": "1h" },
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" },
                               "retry": { "attempts": 2, "backoff": "30s" } } }
    });
    let wf = f.save(&owner, &doc).await.unwrap();
    sqlx::query(
        "UPDATE p_flows.versions
            SET document = jsonb_set(document::jsonb, '{steps,deploy,retry,backoff}', '\"999999999d\"')
          WHERE workflow_id = $1",
    )
    .bind(&wf)
    .execute(h.pool())
    .await
    .unwrap();
    let (run, program) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..3 {
        finish(&h).await;
        h.advance(Duration::from_mins(30));
    }
    finish(&h).await;
    let id = ProgramId::parse(&program).unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(last_error(&view, "deploy"), "deadline_exceeded", "{view}");
}

/// The child run a parent run started.
async fn child_of(h: &ProgramHarness, run: &str) -> String {
    sqlx::query_scalar("SELECT id FROM p_flows.runs WHERE parent_run = $1")
        .bind(run)
        .fetch_one(h.pool())
        .await
        .unwrap()
}

/// A `run_workflow` step whose child run outlives the step's timeout fails, and its child
/// run is cancelled with its work (control: within the timeout both are running; a child that
/// ends wakes its parent at once, as `run_workflow_runs_a_child_and_nesting_stops_at_three`
/// shows without moving the clock).
#[tokio::test]
async fn a_child_run_past_its_steps_timeout_is_canceled_with_the_step() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 1000);
    let owner = f.owner_principal();
    let leaf = f.save(&owner, &leaf_and_parent(None)).await.unwrap();
    let mut parent = leaf_and_parent(Some(&leaf));
    parent["steps"]["child"]["timeout"] = json!("2m");
    let parent = f.save(&owner, &parent).await.unwrap();
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    let child = child_of(&h, &run).await;
    h.advance(Duration::from_mins(1));
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "running", "control");
    assert_eq!(
        f.view(&child).await.unwrap()["status"],
        "running",
        "control"
    );
    h.advance(Duration::from_mins(2));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(last_error(&view, "child").contains("timeout"), "{view}");
    assert_eq!(f.view(&child).await.unwrap()["status"], "canceled");
    assert_eq!(kinds.deploy.cancels(), [format!("{child}:deploy:1")]);
}

/// A workflow that runs itself, directly or through another, is refused at save (control:
/// running another workflow saves); a run that finds its own workflow above it fails the step
/// instead of queueing behind itself.
#[tokio::test]
async fn a_workflow_never_runs_itself() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let leaf = f.save(&owner, &leaf_and_parent(None)).await.unwrap();
    let parent = f.save(&owner, &leaf_and_parent(Some(&leaf))).await.unwrap();
    let itself = f
        .save_version(&owner, &parent, &leaf_and_parent(Some(&parent)))
        .await
        .unwrap_err();
    assert!(itself.to_string().contains("cycle"), "{itself}");
    let through = f
        .save_version(&owner, &leaf, &leaf_and_parent(Some(&parent)))
        .await
        .unwrap_err();
    assert!(through.to_string().contains("cycle"), "{through}");
    // A version written past the save check: the run refuses it.
    sqlx::query(
        "UPDATE p_flows.versions
            SET document = jsonb_set(document, '{steps,child,with,workflow}', to_jsonb(workflow_id))
          WHERE workflow_id = $1",
    )
    .bind(&parent)
    .execute(h.pool())
    .await
    .unwrap();
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(last_error(&view, "child").contains("cycle"), "{view}");
}

/// A paused workflow does not run as a child run (control: once resumed it does).
#[tokio::test]
async fn a_paused_workflow_does_not_run_as_a_child() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let leaf = f.save(&owner, &leaf_and_parent(None)).await.unwrap();
    let parent = f.save(&owner, &leaf_and_parent(Some(&leaf))).await.unwrap();
    let set_state = |state: &'static str| {
        let leaf = leaf.clone();
        let pool = h.pool().clone();
        async move {
            sqlx::query("UPDATE p_flows.workflows SET state = $2 WHERE id = $1")
                .bind(&leaf)
                .bind(state)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    set_state("paused").await;
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        last_error(&view, "child").contains("workflow_paused"),
        "{view}"
    );
    assert_eq!(kinds.deploy.total(), 0);
    set_state("active").await;
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    assert_eq!(kinds.deploy.total(), 1);
}

/// One deploy on `inputs.app`.
fn one_deploy() -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Deploy",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } } }
    })
}

/// A cancel that arrives after a step's start was lost with its transaction still reaches
/// the work: the kind looks it up by the attempt's key, read-only, for its handle, then it is
/// cancelled; the kind is never started again (control: a run cancelled before any step
/// began starts nothing).
#[tokio::test]
async fn a_cancel_reaches_work_whose_start_was_lost() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 100);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &one_deploy()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    h.crash_at("call", Point::BeforeCommit);
    finish(&h).await;
    assert_eq!(kinds.deploy.total(), 1, "the kind started");
    f.cancel(&owner, &run).await.unwrap();
    let h = h.restart();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(kinds.deploy.cancels(), [format!("{run}:deploy:1")]);
    assert_eq!(kinds.deploy.total(), 1, "the same work, not a second one");
    assert_eq!(
        kinds.deploy.start_calls(),
        1,
        "looked up, never started again"
    );
    // Control: a run cancelled before its step began starts nothing.
    let (early, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    f.cancel(&owner, &early).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&early).await.unwrap()["status"], "canceled");
    assert_eq!(kinds.deploy.total(), 1);
}

/// One step of `kind` on `{{inputs.app}}`.
fn one_step(kind: &str) -> Value {
    json!({
        "schema": "ever-flow/v1", "name": kind,
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "go": { "kind": kind, "on": { "resource": "{{inputs.app}}" } } }
    })
}

/// A cancel never starts work. A deploy whose start never reached its work (and whose
/// transaction was lost) is looked up by its key, found not started, and nothing runs; a
/// notification whose transaction was lost is not recorded as told; a kind that cannot look its
/// work up has the attempt closed saying so (control: each run ends canceled, as before).
#[tokio::test]
async fn a_cancel_never_starts_work_nor_claims_a_notification() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let mut h = h;
    kinds.deploy.script(0, true, 100);
    kinds.deploy.lose_starts(1);
    kinds.notify.emitting();
    kinds.rollback.script(0, true, 100);
    kinds.rollback.blind();
    let mut tell = one_step("notify");
    tell["steps"]["go"].as_object_mut().unwrap().remove("on");
    tell["inputs"] = json!({});
    for (kind, doc) in [
        ("deploy", one_step("deploy")),
        ("notify", tell),
        ("rollback", one_step("rollback")),
    ] {
        let wf = f.save(&owner, &doc).await.unwrap();
        let inputs = if kind == "notify" {
            json!({})
        } else {
            json!({ "app": "res_app" })
        };
        let (run, _) = f.run(&owner, &wf, &inputs).await.unwrap();
        h.crash_at("call", Point::BeforeCommit);
        finish(&h).await;
        f.cancel(&owner, &run).await.unwrap();
        h = h.restart();
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "canceled", "{kind}: {view}");
        assert_eq!(statuses(&view)["go"], "canceled", "{kind}: {view}");
        let key = format!("{run}:go:1");
        match kind {
            "deploy" => {
                assert_eq!(kinds.deploy.total(), 0, "the cancel started no deploy");
                assert_eq!(kinds.deploy.start_calls(), 1);
                assert!(kinds.deploy.cancels().is_empty());
            }
            "notify" => {
                assert_eq!(kinds.notify.emitted(&key), 1, "never started again");
                assert_eq!(kinds.notify.start_calls(), 1);
            }
            _ => {
                assert!(
                    last_error(&view, "go").contains("could not be looked up"),
                    "{view}"
                );
                assert_eq!(kinds.rollback.start_calls(), 1);
                assert!(kinds.rollback.cancels().is_empty());
            }
        }
    }
}

/// A step whose start runs past its budget each time it is tried fails with
/// its run once the engine gives up, with the budget in its reason, rather than being closed
/// `canceled` (control: after the first try the attempt is `pending` and the run open, waiting to
/// try again).
#[tokio::test]
async fn a_step_whose_start_runs_past_its_budget_each_try_fails_with_its_run() {
    let Some((h, f, kinds)) = setup_with(|f| f.short_steps(3)).await else {
        return;
    };
    // Two minutes, against a start's budget of five seconds.
    kinds.deploy.stall(Duration::from_mins(2));
    let owner = f.owner_principal();
    let wf = f.save(&owner, &one_deploy()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(
        (view["status"].as_str(), statuses(&view)["deploy"].as_str()),
        (Some("running"), "pending"),
        "control: {view}"
    );
    for _ in 0..3 {
        // Past each try's back-off.
        h.advance(Duration::from_secs(10));
        finish(&h).await;
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let deploy = view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "deploy")
        .unwrap();
    let error = deploy["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            deploy["status"].as_str(),
            error.contains("gave up after 3 attempts: the step ran past its budget of 5s")
        ),
        (Some("failed"), true),
        "{view}"
    );
    assert_eq!(kinds.deploy.start_calls(), 3);
}

/// A step whose start committed (its handle kept) and whose poll runs past its budget each time
/// it is tried is closed `canceled` when the engine gives up and fails the run: its work is looked
/// at once, still running, and cancelled. The rule for a start that never committed does not
/// apply; the poll path is a known limit.
/// Control: after the first stalled poll the attempt is `running` and the run open.
#[tokio::test]
async fn a_step_whose_poll_runs_past_its_budget_each_try_is_closed_canceled_with_its_run() {
    let Some((h, f, kinds)) = setup_with(|f| f.short_steps(3)).await else {
        return;
    };
    kinds.deploy.script(0, true, 100);
    // Two minutes each, against a poll's budget of five seconds; the look before the cancel is
    // the fourth poll, and answers.
    kinds.deploy.stall_polls(3);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &one_deploy()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(10));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(
        (view["status"].as_str(), statuses(&view)["deploy"].as_str()),
        (Some("running"), "running"),
        "control: {view}"
    );
    for _ in 0..3 {
        // Past each try's back-off.
        h.advance(Duration::from_secs(10));
        finish(&h).await;
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let error = last_error(&view, "deploy");
    assert_eq!(
        (
            statuses(&view)["deploy"].as_str(),
            error.contains("gave up after 3 attempts: the step ran past its budget of 5s")
        ),
        ("canceled", true),
        "{view}"
    );
    assert_eq!(kinds.deploy.start_calls(), 1);
    assert_eq!(kinds.deploy.cancels(), [format!("{run}:deploy:1")]);
}

/// A step whose attempt never began (each try's mark
/// refused for now, so the kind was never reached) is closed `canceled` when the engine gives up
/// and fails the run: no work of it can run. Control: after the first try the run
/// is open and the attempt not yet shown (it was never marked).
#[tokio::test]
async fn a_step_that_never_began_is_closed_canceled_with_its_failed_run() {
    let Some((h, f, kinds)) = setup_with(|f| f.short_steps(3)).await else {
        return;
    };
    // The mark an attempt gets before its kind starts is refused for now, each time.
    sqlx::query(
        "CREATE FUNCTION p_flows.test_refuse_began() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'scripted: the attempt cannot be marked now'; END $$",
    )
    .execute(h.pool())
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER test_refuse_began BEFORE INSERT ON p_flows.run_steps FOR EACH ROW
         WHEN (NEW.status = 'pending' AND NEW.step = 'deploy')
         EXECUTE FUNCTION p_flows.test_refuse_began()",
    )
    .execute(h.pool())
    .await
    .unwrap();
    let owner = f.owner_principal();
    let wf = f.save(&owner, &one_deploy()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(
        (view["status"].as_str(), statuses(&view).get("deploy")),
        (Some("running"), None),
        "control: {view}"
    );
    for _ in 0..3 {
        // Past each try's back-off.
        h.advance(Duration::from_secs(10));
        finish(&h).await;
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let error = last_error(&view, "deploy");
    assert_eq!(
        (
            statuses(&view).get("deploy").map(String::as_str),
            error.contains("gave up after 3 attempts")
                && error.contains("the attempt cannot be marked now")
        ),
        (Some("canceled"), true),
        "{view}"
    );
    assert_eq!(kinds.deploy.start_calls(), 0, "the kind was never reached");
}

/// A run whose step's work cannot be stopped still closes. A cancel the kind refuses for good
/// is recorded on the attempt ("could not be stopped") and the run ends canceled with its event;
/// a cancel that keeps failing until the engine gives up leaves a run the next read closes, with
/// its event and its attempt, from `flows.runs.get` as from `flows.runs.list` (control: before
/// the engine gave up, the run was open).
#[tokio::test]
async fn a_run_whose_work_cannot_be_stopped_still_closes() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    kinds.deploy.script(0, true, 100);
    kinds.deploy.cancel_refuses();
    let wf = f.save(&owner, &one_step("deploy")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    f.cancel(&owner, &run).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert!(
        last_error(&view, "go").contains("could not be stopped"),
        "{view}"
    );
    assert_eq!(events(&h, "flows.run.canceled", &run).await, 1);

    kinds.backup.script(0, true, 100);
    kinds.backup.cancel_fails(1000);
    let mut stuck = Vec::new();
    let mut wf = String::new();
    for _ in 0..2 {
        // Each its own workflow: a second run of one would queue behind the first.
        wf = f.save(&owner, &one_step("backup")).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        f.cancel(&owner, &run).await.unwrap();
        stuck.push(run);
    }
    finish(&h).await;
    let open = |run: &String| {
        let pool = h.pool().clone();
        let run = run.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT status FROM p_flows.runs WHERE id = $1")
                .bind(run)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(open(&stuck[0]).await, "running", "control: still stopping");
    for _ in 0..40 {
        h.advance(Duration::from_mins(1));
        finish(&h).await;
    }
    for run in &stuck {
        assert_eq!(
            open(run).await,
            "running",
            "the engine gave up, the run is open"
        );
    }
    let view = f.view(&stuck[0]).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        view["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("compensation failed"),
        "{view}"
    );
    assert_eq!(statuses(&view)["go"], "canceled", "{view}");
    assert!(
        last_error(&view, "go").contains("could not be stopped"),
        "{view}"
    );
    assert_eq!(events(&h, "flows.run.failed", &stuck[0]).await, 1);
    let listed = f.list(&wf).await.unwrap();
    let second = listed["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == stuck[1].as_str())
        .cloned()
        .unwrap();
    assert_eq!(second["status"], "failed", "{listed}");
    assert_eq!(events(&h, "flows.run.failed", &stuck[1]).await, 1);
    // Read again: closed once.
    f.view(&stuck[0]).await.unwrap();
    assert_eq!(events(&h, "flows.run.failed", &stuck[0]).await, 1);
}

/// A step whose outcome committed before the cancel keeps it: the finished deploy stays
/// `succeeded` (so a replay copies it) and its work is not cancelled (control: the run ends
/// canceled and the step after it never runs).
#[tokio::test]
async fn a_cancel_keeps_an_outcome_that_already_committed() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 1);
    let owner = f.owner_principal();
    let mut doc = one_deploy();
    doc["steps"]["tell"] = json!({ "kind": "notify", "with": { "title": "deployed" } });
    doc["edges"] = json!([{ "from": "deploy", "to": "tell", "when": "success" }]);
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    h.crash_at("poll", Point::AfterCommit);
    finish(&h).await;
    f.cancel(&owner, &run).await.unwrap();
    let h = h.restart();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(statuses(&view)["deploy"], "succeeded", "{view}");
    assert!(kinds.deploy.cancels().is_empty());
    assert_eq!(kinds.notify.total(), 0);
}

/// A kind that needs no permission (as `check`, `wait` and `http_request` declare none).
fn free_kind(f: &Fixture) -> Arc<Recording> {
    let free = Recording::new(json!({}));
    assert!(
        f.steps()
            .register(
                StepKindSpec::new("look", "test", "look"),
                Runner::Code(free.clone())
            )
            .taken()
    );
    free
}

fn looking() -> Value {
    json!({ "schema": "ever-flow/v1", "name": "Look", "steps": { "look": { "kind": "look" } } })
}

/// A workflow whose steps need no permission stops when its saver leaves the workspace: the
/// run is refused, the workflow pauses with its event and audit row, and nothing ran
/// (control: while the saver is a member it runs).
#[tokio::test]
async fn a_saver_who_left_stops_a_workflow_whose_steps_need_no_permission() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let free = free_kind(&f);
    let admin = f.member("admin").await.unwrap();
    let saver = Fixture::person(admin);
    let wf = f.save(&saver, &looking()).await.unwrap();
    let owner = f.owner_principal();
    let (first, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(
        f.view(&first).await.unwrap()["status"],
        "succeeded",
        "control"
    );
    f.remove(admin).await.unwrap();
    let (second, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&second).await.unwrap();
    assert_eq!(view["status"], "refused", "{view}");
    assert!(
        view["reason"]
            .as_str()
            .is_some_and(|r| r.contains("no longer a member")),
        "{view}"
    );
    assert_eq!(free.total(), 1, "nothing ran");
    let (state, reason) = f.workflow_state(&wf).await.unwrap();
    assert_eq!(
        (state.as_str(), reason.as_deref()),
        ("paused", Some("saver_lost_access"))
    );
    let paused: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = 'flows.paused' AND data->>'id' = $1",
    )
    .bind(&wf)
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(paused, 1);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'flows.paused' AND target = $1",
    )
    .bind(&wf)
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

/// A version saved with an API key stops running once the key is revoked (control:
/// before that it runs).
#[tokio::test]
async fn a_version_saved_with_a_revoked_key_does_not_run() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let free = free_kind(&f);
    let admin = f.member("admin").await.unwrap();
    let key = f.api_key(admin, &[]).await.unwrap();
    let wf = f.save(&key, &looking()).await.unwrap();
    let owner = f.owner_principal();
    let (first, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(
        f.view(&first).await.unwrap()["status"],
        "succeeded",
        "control"
    );
    f.revoke(&key).await.unwrap();
    let (second, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&second).await.unwrap();
    assert_eq!(view["status"], "refused", "{view}");
    assert!(
        view["reason"]
            .as_str()
            .is_some_and(|r| r.contains("API key")),
        "{view}"
    );
    assert_eq!(free.total(), 1);
}

/// A workflow that waits an hour, then does `then` (a step of that kind, `on` for a target).
fn wait_then(name: &str, then: Value) -> Value {
    json!({
        "schema": "ever-flow/v1", "name": name,
        "steps": { "hold": { "kind": "pause", "with": { "for": "1h" } }, "then": then },
        "edges": [{ "from": "hold", "to": "then", "when": "success" }]
    })
}

/// The saver, key and permission checks run before every step, not only at the start. A run
/// whose saver's key is revoked, whose saver leaves, or whose saver is demoted below the next
/// step's permission while it waits stops before that step (`refused`, the workflow paused) and
/// nothing after the wait runs. The wait itself had finished when the next look came, so it is
/// recorded as it ended, `succeeded` (the look polls first). Control: with the key
/// working throughout, the step after the wait runs.
#[tokio::test]
async fn a_saver_lost_while_a_run_waits_stops_its_next_step() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let free = free_kind(&f);
    let spec = StepKindSpec {
        lasts: &["/for"],
        cancellable: true,
        ..StepKindSpec::new("pause", "test", "pause")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(Arc::new(Sleeper)))
            .taken()
    );
    let owner = f.owner_principal();
    let look = json!({ "kind": "look" });
    let admin = f.member("admin").await.unwrap();
    let key = f.api_key(admin, &[]).await.unwrap();
    let by_key = f
        .save(&key, &wait_then("By key", look.clone()))
        .await
        .unwrap();
    let (run, _) = f.run(&owner, &by_key, &json!({})).await.unwrap();
    finish(&h).await;
    h.advance(Duration::from_hours(1));
    finish(&h).await;
    assert_eq!(
        f.view(&run).await.unwrap()["status"],
        "succeeded",
        "control"
    );
    assert_eq!(free.total(), 1);

    let leaver = f.member("admin").await.unwrap();
    let by_leaver = f
        .save(&Fixture::person(leaver), &wait_then("By a leaver", look))
        .await
        .unwrap();
    let demoted = f.member("admin").await.unwrap();
    let by_demoted = f
        .save(
            &Fixture::person(demoted),
            &wait_then(
                "By a demoted admin",
                json!({ "kind": "deploy", "on": { "resource": "res_app" } }),
            ),
        )
        .await
        .unwrap();
    let mut waiting = Vec::new();
    for wf in [&by_key, &by_leaver, &by_demoted] {
        waiting.push((wf, f.run(&owner, wf, &json!({})).await.unwrap().0));
    }
    finish(&h).await;
    f.revoke(&key).await.unwrap();
    f.remove(leaver).await.unwrap();
    f.set_role(demoted, "member").await.unwrap();
    h.advance(Duration::from_hours(1));
    finish(&h).await;
    for ((wf, run), why) in waiting.iter().zip([
        "API key",
        "no longer a member",
        "step `then` needs `test:run`",
    ]) {
        let view = f.view(run).await.unwrap();
        assert_eq!(view["status"], "refused", "{why}: {view}");
        assert!(
            view["reason"].as_str().is_some_and(|r| r.contains(why)),
            "{why}: {view}"
        );
        assert_eq!(statuses(&view)["hold"], "succeeded", "{why}: {view}");
        assert_eq!(f.workflow_state(wf).await.unwrap().0, "paused", "{why}");
    }
    assert_eq!(free.total(), 1, "nothing looked after the wait");
    assert_eq!(kinds.deploy.total(), 0, "nothing deployed after the wait");
}

/// A replay asks its approval again (nothing it gates is copied), is refused while the
/// workflow is paused, and takes the workflow's start lock (`skip_while_running`). A manual
/// run writes its audit row and its `flows.run.queued` event (control: the replay runs once the
/// workflow is resumed and free).
#[tokio::test]
async fn a_replay_asks_its_approval_again_and_respects_pause_and_concurrency() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.check.script(1, false, 0);
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Approved deploy",
        "settings": { "concurrency": "skip_while_running" },
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": {
            "ok": { "kind": "approve", "with": { "plan_text": "deploy main" } },
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } },
            "check": { "kind": "check", "with": { "url": "{{steps.deploy.address}}" } }
        },
        "edges": [
            { "from": "ok", "to": "deploy", "when": "success" },
            { "from": "deploy", "to": "check", "when": "success" }
        ]
    });
    let owner = f.owner_principal();
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    // The manual run is audited and announced as it is created.
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'flows.run' AND target = $1",
    )
    .bind(&wf)
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(audited, 1);
    assert_eq!(events(&h, "flows.run.queued", &run).await, 1);
    finish(&h).await;
    f.approve(&owner, &run, "ok", true).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "failed");

    let set_state = |state: &'static str| {
        let wf = wf.clone();
        let pool = h.pool().clone();
        async move {
            sqlx::query("UPDATE p_flows.workflows SET state = $2 WHERE id = $1")
                .bind(&wf)
                .bind(state)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    set_state("paused").await;
    let paused = f.replay(&owner, &run, None, false).await.unwrap_err();
    assert!(paused.to_string().contains("workflow_paused"), "{paused}");
    set_state("active").await;
    let (open, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let busy = f.replay(&owner, &run, None, false).await.unwrap_err();
    assert!(busy.to_string().contains("already_running"), "{busy}");
    f.cancel(&owner, &open).await.unwrap();
    finish(&h).await;

    let deploys = kinds.deploy.total();
    let replayed = f.replay(&owner, &run, None, false).await.unwrap();
    assert_eq!(replayed["from"], "check");
    assert_eq!(replayed["copied"], json!([]), "{replayed}");
    let again = replayed["run"].as_str().unwrap();
    finish(&h).await;
    assert_eq!(
        f.view(again).await.unwrap()["status"],
        "waiting",
        "the approval is asked again"
    );
    assert_eq!(kinds.deploy.total(), deploys, "nothing it gates ran");
}

/// A child run of a workflow that skips a run while one runs is refused while one is open
/// (control: once it is not, the child runs).
#[tokio::test]
async fn a_child_run_respects_its_workflows_concurrency() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 100);
    let owner = f.owner_principal();
    let mut leaf = leaf_and_parent(None);
    leaf["settings"] = json!({ "concurrency": "skip_while_running" });
    let leaf = f.save(&owner, &leaf).await.unwrap();
    let parent = f.save(&owner, &leaf_and_parent(Some(&leaf))).await.unwrap();
    let (ahead, _) = f
        .run(&owner, &leaf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        last_error(&view, "child").contains("already_running"),
        "{view}"
    );
    f.cancel(&owner, &ahead).await.unwrap();
    finish(&h).await;
    kinds.deploy.script(0, true, 0);
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(
        f.view(&run).await.unwrap()["status"],
        "succeeded",
        "control"
    );
}

/// Whoever names a step's target through an input must be allowed to do that step
/// themselves (it runs with the saver's rights): a key limited to `flows:run` cannot start a deploy
/// on the resource it names (control: a key that also holds the deploy's permission can, and a
/// run that names no target needs only `flows:run`).
#[tokio::test]
async fn whoever_names_a_target_may_do_the_step_on_it() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let wf = f.save(&owner, &one_deploy()).await.unwrap();
    let admin = f.member("admin").await.unwrap();
    let runs_only = f.api_key(admin, &["flows:run"]).await.unwrap();
    let refused = f
        .run(&runs_only, &wf, &json!({ "app": "res_other" }))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, OneError::Forbidden(_)) && refused.to_string().contains("test:run"),
        "{refused}"
    );
    assert_eq!(kinds.deploy.total(), 0);
    let both = f.api_key(admin, &["flows:run", "test:run"]).await.unwrap();
    let (run, _) = f
        .run(&both, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let mut fixed = one_deploy();
    fixed["inputs"] = json!({});
    fixed["steps"]["deploy"]["on"]["resource"] = json!("res_app");
    let fixed = f.save(&owner, &fixed).await.unwrap();
    f.run(&runs_only, &fixed, &json!({})).await.unwrap();
}

/// The parent of `child` (a workflow with an `app` input) that gives it `app`: `value` is a
/// literal or `{{inputs.app}}` (the parent then takes `app` itself).
fn handing(child: &str, value: &str) -> Value {
    let mut doc = json!({
        "schema": "ever-flow/v1", "name": "Parent",
        "steps": { "child": { "kind": "run_workflow", "with": { "workflow": child, "inputs": { "app": value } } } }
    });
    if value.contains("inputs.") {
        doc["inputs"] = json!({ "app": { "type": "resource", "required": true } });
    }
    doc
}

/// `run_workflow` lends nobody its child's rights. A key that may save and run workflows but
/// not deploy cannot save a parent that hands a deploying child its target, directly or through
/// a chain of three (`permission.missing`); cannot start an owner's parent that forwards its own
/// input there (`input_target`); and a parent saved before its child aimed at the input, or a
/// start made before, is refused when the child would start (the step fails, nothing deploys).
/// Control: the owner's parents run the child's deploy.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "the save, start and run-time halves of one rule"
)]
async fn run_workflow_lends_nobody_its_childs_rights() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let admin = f.member("admin").await.unwrap();
    let writer = f
        .api_key(admin, &["flows:read", "flows:write", "flows:run"])
        .await
        .unwrap();
    let child = f.save(&owner, &one_deploy()).await.unwrap();
    // At save: a literal target, and one handed on through a middle workflow.
    let refused = f
        .save(&writer, &handing(&child, "res_prod"))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("permission.missing")
            && refused.to_string().contains("test:run"),
        "{refused}"
    );
    let middle = f
        .save(&owner, &handing(&child, "{{inputs.app}}"))
        .await
        .unwrap();
    let refused = f
        .save(&writer, &handing(&middle, "res_prod"))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("test:run"), "{refused}");
    // At start: the writer cannot pass the target through the owner's parent, nor two levels down.
    for parent in [
        &middle,
        &f.save(&owner, &handing(&middle, "{{inputs.app}}"))
            .await
            .unwrap(),
    ] {
        let refused = f
            .run(&writer, parent, &json!({ "app": "res_prod" }))
            .await
            .unwrap_err();
        assert!(
            matches!(refused, OneError::Forbidden(_))
                && refused.to_string().contains("input_target")
                && refused.to_string().contains("test:run"),
            "{refused}"
        );
    }
    assert_eq!(kinds.deploy.total(), 0);
    // At run time: the child aims at `app` only after the parent was saved, or started.
    let mut idle = one_deploy();
    idle["steps"]["deploy"]["on"]["resource"] = json!("res_fixed");
    let late = f.save(&owner, &idle).await.unwrap();
    let saved_before = f.save(&writer, &handing(&late, "res_prod")).await.unwrap();
    let mut forwarding = handing(&late, "{{inputs.app}}");
    forwarding["steps"]["prep"] = json!({ "kind": "backup", "on": { "resource": "res_own" } });
    forwarding["edges"] = json!([{ "from": "prep", "to": "child", "when": "success" }]);
    let forwarding = f.save(&owner, &forwarding).await.unwrap();
    let (started_before, _) = f
        .run(&writer, &forwarding, &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    f.save_version(&owner, &late, &one_deploy()).await.unwrap();
    let (by_owner, _) = f.run(&owner, &saved_before, &json!({})).await.unwrap();
    finish(&h).await;
    for run in [&by_owner, &started_before] {
        let view = f.view(run).await.unwrap();
        assert_eq!(view["status"], "failed", "{view}");
        assert!(
            last_error(&view, "child").contains("input_target")
                && last_error(&view, "child").contains("test:run"),
            "{view}"
        );
    }
    assert_eq!(kinds.deploy.total(), 0, "nothing deployed");
    // Control: the owner's parents run the child, with a literal and with a forwarded input.
    let (run, _) = f
        .run(
            &owner,
            &f.save(&owner, &handing(&child, "res_app")).await.unwrap(),
            &json!({}),
        )
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let (run, _) = f
        .run(&owner, &forwarding, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    assert_eq!(kinds.deploy.total(), 2, "both children deployed");
}

/// A replay is checked as a start is, against the version it runs. A key limited to
/// `flows:run` ran a version whose deploy took no input; once the deploy acts on `{{inputs.app}}`,
/// replaying that run on the latest version with the value the key gave is refused
/// (`input_target`) and nothing deploys. Control: the same replay on its pinned version runs, a
/// replay whose value is the saver's default runs, and the owner's replay on the latest runs.
#[tokio::test]
async fn a_replay_is_checked_as_a_start_against_the_version_it_runs() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(2, false, 0);
    let owner = f.owner_principal();
    let mut doc = json!({
        "schema": "ever-flow/v1", "name": "Replayed",
        "inputs": { "app": { "type": "resource", "default": "res_app" } },
        "steps": { "deploy": { "kind": "deploy", "on": { "resource": "res_fixed" } } }
    });
    let wf = f.save(&owner, &doc).await.unwrap();
    let admin = f.member("admin").await.unwrap();
    let runs_only = f.api_key(admin, &["flows:run"]).await.unwrap();
    let (given, _) = f
        .run(&runs_only, &wf, &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    finish(&h).await;
    let (defaulted, _) = f.run(&runs_only, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    for run in [&given, &defaulted] {
        assert_eq!(f.view(run).await.unwrap()["status"], "failed", "{run}");
    }
    doc["steps"]["deploy"]["on"]["resource"] = json!("{{inputs.app}}");
    f.save_version(&owner, &wf, &doc).await.unwrap();
    let before = kinds.deploy.total();
    let refused = f.replay(&runs_only, &given, None, true).await.unwrap_err();
    assert!(
        matches!(refused, OneError::Forbidden(_))
            && refused.to_string().contains("input_target")
            && refused.to_string().contains("test:run"),
        "{refused}"
    );
    finish(&h).await;
    assert_eq!(kinds.deploy.total(), before, "nothing deployed");
    // Controls: the pinned version, the saver's default, and the owner.
    for (who, run, latest) in [
        (&runs_only, &given, false),
        (&runs_only, &defaulted, true),
        (&owner, &given, true),
    ] {
        let replayed = f.replay(who, run, None, latest).await.unwrap();
        finish(&h).await;
        let view = f.view(replayed["run"].as_str().unwrap()).await.unwrap();
        assert_eq!(view["status"], "succeeded", "{view}");
    }
    assert_eq!(kinds.deploy.total(), before + 3);
}

/// A workflow whose saver lost access is taken over by saving the same document again
/// with `take_over`: a new version held to the new saver's rights, so it runs again (control:
/// the same save without it makes no version).
#[tokio::test]
async fn the_same_document_saved_with_take_over_runs_with_the_new_savers_rights() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let admin = f.member("admin").await.unwrap();
    let saver = Fixture::person(admin);
    let wf = f.save(&saver, &one_deploy()).await.unwrap();
    f.set_role(admin, "member").await.unwrap();
    let owner = f.owner_principal();
    let (refused, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&refused).await.unwrap()["status"], "refused");
    // Control: the same document saved again makes no version.
    f.save_version(&owner, &wf, &one_deploy()).await.unwrap();
    let versions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_flows.versions WHERE workflow_id = $1")
            .bind(&wf)
            .fetch_one(h.pool())
            .await
            .unwrap();
    assert_eq!(versions, 1);
    let taken = f.take_over(&owner, &wf, &one_deploy()).await.unwrap();
    assert_eq!(taken["changed"], true, "{taken}");
    assert_eq!(taken["version"], 2, "{taken}");
    sqlx::query(
        "UPDATE p_flows.workflows SET state = 'active', paused_reason = NULL WHERE id = $1",
    )
    .bind(&wf)
    .execute(h.pool())
    .await
    .unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    assert_eq!(kinds.deploy.total(), 1);
}

/// Two starts at once of a workflow that skips a run while one runs start exactly one run;
/// the other is refused `already_running` (the start lock decides).
#[tokio::test]
async fn two_starts_at_once_of_a_skipping_workflow_start_one_run() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 100);
    let owner = f.owner_principal();
    let mut doc = one_deploy();
    doc["settings"] = json!({ "concurrency": "skip_while_running" });
    let wf = f.save(&owner, &doc).await.unwrap();
    let inputs = json!({ "app": "res_app" });
    let (a, b) = tokio::join!(f.run(&owner, &wf, &inputs), f.run(&owner, &wf, &inputs));
    let refused: Vec<String> = [&a, &b]
        .into_iter()
        .filter_map(|r| r.as_ref().err().map(ToString::to_string))
        .collect();
    assert_eq!(refused.len(), 1, "{a:?} {b:?}");
    assert!(refused[0].contains("already_running"), "{refused:?}");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM p_flows.runs WHERE workflow_id = $1")
        .bind(&wf)
        .fetch_one(h.pool())
        .await
        .unwrap();
    assert_eq!(runs, 1);
}

/// A log answer stops at a byte cap and says so (control: a short log comes whole).
#[tokio::test]
async fn a_long_log_answer_stops_at_its_cap() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let wf = f.save(&owner, &one_deploy()).await.unwrap();
    let mut runs = Vec::new();
    for lines in [1500, 10] {
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO p_flows.run_logs (run_id, step, attempt, seq, line)
             SELECT $1, 'deploy', 1, g, repeat('x', 1000) FROM generate_series(1, $2) g",
        )
        .bind(&run)
        .bind(lines)
        .execute(h.pool())
        .await
        .unwrap();
        runs.push(run);
    }
    let long = f.logs(&runs[0]).await.unwrap();
    let bytes: usize = long["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["line"].as_str().unwrap().len())
        .sum();
    assert!(bytes <= 1024 * 1024, "{bytes} bytes");
    assert_eq!(long["truncated"], true);
    let short = f.logs(&runs[1]).await.unwrap();
    assert_eq!(short["lines"].as_array().unwrap().len(), 10);
    assert_eq!(short["truncated"], false);
}

/// `one_at_a_time` does what it says, so it saves (it was refused at save until it
/// did, rather than queueing like `queue`): a start by hand while one runs cancels the runs still
/// queued behind the running one (`canceled`, `superseded`) and waits; the running one is left as
/// it is. Control: under `queue` every run runs in turn.
#[tokio::test]
async fn one_at_a_time_by_hand_cancels_the_runs_queued_behind_the_running_one() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let ran = || ("succeeded".to_owned(), None);
    let superseded = || ("canceled".to_owned(), Some("superseded".to_owned()));
    for (rule, expected) in [
        (
            "one_at_a_time",
            vec![ran(), superseded(), superseded(), ran()],
        ),
        ("queue", vec![ran(), ran(), ran(), ran()]),
    ] {
        let mut doc = one_deploy();
        doc["settings"] = json!({ "concurrency": rule });
        let wf = f.save(&owner, &doc).await.unwrap();
        kinds.deploy.script(0, true, 1000);
        let mut runs = Vec::new();
        for _ in 0..4 {
            let (run, _) = f
                .run(&owner, &wf, &json!({ "app": "res_app" }))
                .await
                .unwrap();
            runs.push(run);
            finish(&h).await;
        }
        kinds.deploy.script(0, true, 0);
        for _ in 0..10 {
            h.advance(Duration::from_secs(2));
            finish(&h).await;
        }
        let mut got = Vec::new();
        for run in &runs {
            let view = f.view(run).await.unwrap();
            got.push((
                view["status"].as_str().unwrap().to_owned(),
                view["reason"].as_str().map(str::to_owned),
            ));
        }
        assert_eq!(got, expected, "{rule}");
    }
}

/// A value filled in from an earlier step's output (or a trigger's
/// field) never brings variable syntax with it, which the kind would resolve as the saver. The
/// contract's `placeholder::resolve` already refuses it (`Unresolved::Unsafe`):
/// the step fails before its kind starts (control: a plain output is passed on).
#[tokio::test]
async fn a_filled_in_value_never_brings_a_secret_reference() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let echo = Recording::new(json!({ "value": "${{ secrets.TEAM_TOKEN }}" }));
    assert!(
        f.steps()
            .register(
                StepKindSpec {
                    outputs: &[Output {
                        name: "value",
                        kind: ValueKind::String,
                        description: "",
                    }],
                    ..StepKindSpec::new("echo", "test", "Echo")
                },
                Runner::Code(echo)
            )
            .taken()
    );
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Echo",
        "steps": {
            "echo": { "kind": "echo" },
            "tell": { "kind": "notify", "with": { "title": "said {{steps.echo.value}}" } }
        },
        "edges": [{ "from": "echo", "to": "tell", "when": "success" }]
    });
    let owner = f.owner_principal();
    let wf = f.save(&owner, &doc).await.unwrap();
    let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        last_error(&view, "tell").contains("would read a variable"),
        "{view}"
    );
    assert_eq!(kinds.notify.total(), 0);
    // Control: a plain output is passed on.
    let mut plain = one_deploy();
    plain["steps"]["tell"] =
        json!({ "kind": "notify", "with": { "title": "said {{steps.deploy.address}}" } });
    plain["edges"] = json!([{ "from": "deploy", "to": "tell", "when": "success" }]);
    let plain = f.save(&owner, &plain).await.unwrap();
    let (run, _) = f
        .run(&owner, &plain, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    assert_eq!(
        kinds.notify.inputs()[0].1["title"],
        "said https://app.example.org"
    );
}

/// What each `kind` event of `run` says of `work_may_still_run` (`null` when it says nothing).
async fn may_still_run(h: &ProgramHarness, kind: &str, run: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT COALESCE(data->'work_may_still_run', 'null'::jsonb) FROM one_outbox
          WHERE event_type = $1 AND data->>'id' = $2",
    )
    .bind(kind)
    .bind(run)
    .fetch_all(h.pool())
    .await
    .unwrap()
}

/// A run that ended while its step's work may still run
/// says so on the run itself (`work_may_still_run` on `flows.runs.get` and `flows.runs.list`) and
/// on its ended event: an action-like kind that cannot look up work whose start was lost (lookup
/// `Unknown`), a cancel refused for good, and a timed-out kind that cannot be stopped. Control: a
/// lost start the kind looks up and finds never began, and a run that ends normally, say `false`.
#[tokio::test]
async fn an_ended_run_whose_work_may_still_run_says_so() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let mut h = h;
    let listed_row = |listed: &Value, run: &str| {
        listed["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == run)
            .cloned()
            .unwrap_or_else(|| panic!("{run} not listed: {listed}"))
    };
    // A start whose transaction was lost, then a cancel: the rollback cannot look its work up (an
    // action kind's answer today); the deploy looks it up and finds it never began (control).
    kinds.deploy.script(0, true, 100);
    kinds.deploy.lose_starts(1);
    kinds.rollback.script(0, true, 100);
    kinds.rollback.blind();
    for (kind, may) in [("rollback", true), ("deploy", false)] {
        let wf = f.save(&owner, &one_step(kind)).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        h.crash_at("call", Point::BeforeCommit);
        finish(&h).await;
        f.cancel(&owner, &run).await.unwrap();
        h = h.restart();
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "canceled", "{kind}: {view}");
        assert_eq!(view["work_may_still_run"], json!(may), "{kind}: {view}");
        let listed = f.list(&wf).await.unwrap();
        assert_eq!(
            listed_row(&listed, &run)["work_may_still_run"],
            json!(may),
            "{kind}: {listed}"
        );
        assert_eq!(
            may_still_run(&h, "flows.run.canceled", &run).await,
            vec![json!(may)],
            "{kind}"
        );
    }

    // A cancel the kind refuses for good.
    kinds.backup.script(0, true, 100);
    kinds.backup.cancel_refuses();
    let wf = f.save(&owner, &one_step("backup")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    f.cancel(&owner, &run).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(view["work_may_still_run"], true, "{view}");
    assert_eq!(
        may_still_run(&h, "flows.run.canceled", &run).await,
        vec![json!(true)]
    );

    // A timed-out kind that cannot be stopped: the step fails, the run ends failed, its work may
    // still run.
    let stuck = Recording::new(json!({}));
    stuck.script(0, true, 1000);
    let spec = StepKindSpec {
        on: OnRule::Resource(&[]),
        permission: "test:run",
        cancellable: false,
        ..StepKindSpec::new("deploy_stuck", "test", "deploy_stuck")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(stuck.clone()))
            .taken()
    );
    let wf = f.save(&owner, &timing_out("deploy_stuck")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..5 {
        finish(&h).await;
        h.advance(Duration::from_secs(30));
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(view["work_may_still_run"], true, "{view}");
    assert_eq!(
        may_still_run(&h, "flows.run.failed", &run).await,
        vec![json!(true)]
    );

    // Control: a run that ends normally.
    kinds.deploy.script(0, true, 0);
    let wf = f.save(&owner, &one_step("deploy")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(view["work_may_still_run"], false, "{view}");
    assert_eq!(
        may_still_run(&h, "flows.run.succeeded", &run).await,
        vec![json!(false)]
    );
}

/// A running step's work goes on only while its saver may
/// still do it. The saver leaves the workspace while a slow deploy runs: at the next look (once a
/// minute per running step) its work is cancelled, the attempt closes saying why, the
/// run is refused and the workflow pauses (control: while the saver is a member, a poll leaves
/// the step running).
#[tokio::test]
async fn a_running_step_stops_when_its_saver_loses_access() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 1000);
    let admin = f.member("admin").await.unwrap();
    let wf = f
        .save(&Fixture::person(admin), &one_step("deploy"))
        .await
        .unwrap();
    let owner = f.owner_principal();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(5));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "running", "control: {view}");
    assert_eq!(statuses(&view)["go"], "running", "control: {view}");
    assert!(kinds.deploy.cancels().is_empty(), "control");

    f.remove(admin).await.unwrap();
    h.advance(Duration::from_secs(61));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "refused", "{view}");
    assert!(
        view["reason"]
            .as_str()
            .is_some_and(|r| r.contains("no longer a member")),
        "{view}"
    );
    assert_eq!(statuses(&view)["go"], "canceled", "{view}");
    assert!(
        last_error(&view, "go").contains("no longer a member"),
        "{view}"
    );
    assert_eq!(kinds.deploy.cancels(), vec![format!("{run}:go:1")]);
    assert_eq!(
        view["work_may_still_run"], false,
        "its cancel reached it: {view}"
    );
    let (state, reason) = f.workflow_state(&wf).await.unwrap();
    assert_eq!(
        (state.as_str(), reason.as_deref()),
        ("paused", Some("saver_lost_access"))
    );
}

/// Work that finished before its saver lost access is
/// recorded as it ended. A deploy's work ends between two polls; then its saver leaves. The next
/// poll looks first: the step is `succeeded` with its outputs, nothing is cancelled, and the next
/// step is refused before it starts, so a replay would copy the deploy, not run it again.
#[tokio::test]
async fn finished_work_is_recorded_as_it_ended_when_access_is_lost_after_it() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    // Its first poll (right after it starts) finds it running; its second, done.
    kinds.deploy.script(0, true, 2);
    let admin = f.member("admin").await.unwrap();
    let doc = json!({
        "schema": "ever-flow/v1", "name": "Deploy then back up",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": {
            "go": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" } },
            "then": { "kind": "backup", "on": { "resource": "{{inputs.app}}" } }
        },
        "edges": [{ "from": "go", "to": "then", "when": "success" }]
    });
    let wf = f.save(&Fixture::person(admin), &doc).await.unwrap();
    let owner = f.owner_principal();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(statuses(&f.view(&run).await.unwrap())["go"], "running");
    // Its work ends before the next poll (one poll left), and the saver leaves meanwhile.
    f.remove(admin).await.unwrap();
    h.advance(Duration::from_secs(61));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(
        statuses(&view)["go"],
        "succeeded",
        "recorded as it ended: {view}"
    );
    let go = view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "go")
        .cloned()
        .unwrap();
    assert_eq!(
        go["outputs"]["address"], "https://app.example.org",
        "{view}"
    );
    assert!(
        kinds.deploy.cancels().is_empty(),
        "finished work is not cancelled"
    );
    assert_eq!(view["status"], "refused", "{view}");
    assert!(
        view["reason"]
            .as_str()
            .is_some_and(|r| r.contains("no longer a member")),
        "{view}"
    );
    assert_eq!(kinds.backup.total(), 0, "the next step never started");
    assert_eq!(view["work_may_still_run"], false, "{view}");
}

/// A cancel that the kind takes while its work winds down
/// (its `stopped` answers false) leaves the run saying its work may still run, from the `cancel`
/// label as from the per-poll refusal, and so does a step that was already winding down when the
/// run was cancelled. Control: work that has stopped when it is asked leaves no mark.
#[tokio::test]
async fn a_cancel_whose_work_winds_down_leaves_the_mark() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    kinds.backup.script(0, true, 1000);
    kinds.backup.winds_down(1000);
    kinds.deploy.script(0, true, 1000);
    for (kind, may) in [("backup", true), ("deploy", false)] {
        let wf = f.save(&owner, &one_step(kind)).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        f.cancel(&owner, &run).await.unwrap();
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "canceled", "{kind}: {view}");
        assert_eq!(view["work_may_still_run"], json!(may), "{kind}: {view}");
        assert_eq!(
            may_still_run(&h, "flows.run.canceled", &run).await,
            vec![json!(may)],
            "{kind}"
        );
    }

    // The per-poll refusal stops it the same way.
    let admin = f.member("admin").await.unwrap();
    let wf = f
        .save(&Fixture::person(admin), &one_step("backup"))
        .await
        .unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    f.remove(admin).await.unwrap();
    h.advance(Duration::from_secs(61));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "refused", "{view}");
    assert_eq!(view["work_may_still_run"], true, "{view}");

    // A step already winding down (it timed out and its cancel was taken) when the run is
    // cancelled: it is asked once more, and the run keeps the mark while its work still winds
    // down. Control: work that has wound down by then leaves none.
    kinds.rollback.script(0, true, 1000);
    for (looks, may) in [(2, true), (1, false)] {
        kinds.rollback.winds_down(looks);
        let wf = f.save(&owner, &timing_out("rollback")).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        h.advance(Duration::from_secs(61));
        finish(&h).await;
        let key = format!("{run}:go:1");
        assert!(
            kinds.rollback.cancels().contains(&key),
            "timed out and cancelled"
        );
        f.cancel(&owner, &run).await.unwrap();
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "canceled", "{looks}: {view}");
        assert_eq!(view["work_may_still_run"], json!(may), "{looks}: {view}");
        assert_eq!(
            may_still_run(&h, "flows.run.canceled", &run).await,
            vec![json!(may)],
            "{looks}"
        );
    }
}

/// At the run's deadline the step's work is cancelled and
/// asked once whether it stopped. Work that has stopped (a kind whose cancel answers once it has,
/// as `check`, `http_request` and `wait` do) leaves no mark; work still winding down leaves it.
#[tokio::test]
async fn at_the_deadline_only_work_still_winding_down_leaves_the_mark() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    kinds.deploy.script(0, true, 100_000);
    kinds.backup.script(0, true, 100_000);
    kinds.backup.winds_down(1000);
    for (kind, may) in [("deploy", false), ("backup", true)] {
        let doc = json!({
            "schema": "ever-flow/v1", "name": format!("At the deadline {kind}"),
            "settings": { "timeout": "5m" },
            "inputs": { "app": { "type": "resource", "required": true } },
            "steps": { "go": { "kind": kind, "on": { "resource": "{{inputs.app}}" } } }
        });
        let wf = f.save(&owner, &doc).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        h.advance(Duration::from_mins(6));
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "failed", "{kind}: {view}");
        assert_eq!(
            last_error(&view, "go"),
            "deadline_exceeded",
            "{kind}: {view}"
        );
        assert_eq!(view["work_may_still_run"], json!(may), "{kind}: {view}");
        assert_eq!(
            may_still_run(&h, "flows.run.failed", &run).await,
            vec![json!(may)],
            "{kind}"
        );
    }
}

/// A running step's saver is looked at once a minute at
/// most, not at each poll (a look costs two to four tenancy queries). The saver leaves ten seconds
/// after the start, whose look it passed: the polls of the next forty seconds leave the deploy
/// running; the poll a minute after that look cancels it and refuses the run.
#[tokio::test]
async fn a_running_step_looks_at_its_saver_once_a_minute() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 1000);
    let admin = f.member("admin").await.unwrap();
    let wf = f
        .save(&Fixture::person(admin), &one_step("deploy"))
        .await
        .unwrap();
    let owner = f.owner_principal();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(10));
    finish(&h).await;
    f.remove(admin).await.unwrap();
    for _ in 0..4 {
        h.advance(Duration::from_secs(10));
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "running", "not looked at yet: {view}");
        assert_eq!(statuses(&view)["go"], "running", "{view}");
    }
    assert!(kinds.deploy.cancels().is_empty());
    h.advance(Duration::from_secs(10));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(
        view["status"], "refused",
        "a minute after the last look: {view}"
    );
    assert_eq!(statuses(&view)["go"], "canceled", "{view}");
    assert_eq!(kinds.deploy.cancels(), vec![format!("{run}:go:1")]);
}

/// Attempt `n` of `step` in a run's view (`null` when there is none).
fn attempt(view: &Value, step: &str, n: i64) -> Value {
    view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == step && s["attempt"] == n)
        .cloned()
        .unwrap_or(Value::Null)
}

/// One deploy that times out after a minute and may be tried twice, rolled back when it fails.
fn timing_out_with_undo() -> Value {
    let mut doc = timing_out("deploy");
    doc["steps"]["undo"] = json!({ "kind": "rollback", "on": { "resource": "{{inputs.app}}" } });
    doc["edges"] = json!([{ "from": "go", "to": "undo", "when": "failure" }]);
    doc
}

/// A step past its own timeout is polled once before
/// it is cancelled. Work that ended between its last poll and its timeout is recorded as it ended,
/// `succeeded` with its outputs: nothing is cancelled, no retry starts and the `failure` edge to
/// the rollback does not fire. Control: work still running at the timeout is cancelled and its
/// attempt reads `timeout`.
#[tokio::test]
async fn work_that_ended_by_its_timeout_is_recorded_as_it_ended() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    // Its first look (right after it starts) finds it running; the second, at its timeout, done.
    kinds.deploy.script(0, true, 2);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &timing_out_with_undo()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    // Its next look comes at its timeout; then a retry would have two minutes of its own.
    for _ in 0..3 {
        h.advance(Duration::from_secs(61));
        finish(&h).await;
    }
    let view = f.view(&run).await.unwrap();
    let first = attempt(&view, "go", 1);
    assert_eq!(first["status"], "succeeded", "{view}");
    assert_eq!(
        first["outputs"]["address"], "https://app.example.org",
        "{view}"
    );
    assert!(kinds.deploy.cancels().is_empty(), "nothing was cancelled");
    assert_eq!(kinds.deploy.total(), 1, "no retry started");
    assert_eq!(statuses(&view)["undo"], "skipped", "{view}");
    assert_eq!(kinds.rollback.total(), 0, "no rollback");
    assert_eq!(view["status"], "succeeded", "{view}");

    // Control: work still running at its timeout.
    kinds.deploy.script(0, true, 1000);
    let wf = f.save(&owner, &timing_out_with_undo()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(61));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    let first = attempt(&view, "go", 1);
    assert_eq!(first["status"], "failed", "{view}");
    assert_eq!(first["error"], "timeout", "{view}");
    assert_eq!(kinds.deploy.cancels(), [format!("{run}:go:1")]);
}

/// At the run's deadline, work that ended between its last poll and the run's deadline is
/// recorded as it ended, with its outputs, and the run ends as its steps did. Control: work still
/// running at the deadline is cancelled and reads `deadline_exceeded`.
#[tokio::test]
async fn work_that_ended_by_the_run_deadline_is_recorded_as_it_ended() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let mut doc = one_deploy();
    doc["settings"] = json!({ "timeout": "1m" });
    for (slow, ended) in [(2, true), (1000, false)] {
        kinds.deploy.script(0, true, slow);
        let wf = f.save(&owner, &doc).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        h.advance(Duration::from_secs(61));
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        let deploy = attempt(&view, "deploy", 1);
        let key = format!("{run}:deploy:1");
        if ended {
            assert_eq!(deploy["status"], "succeeded", "{view}");
            assert_eq!(
                deploy["outputs"]["address"], "https://app.example.org",
                "{view}"
            );
            assert!(!kinds.deploy.cancels().contains(&key), "not cancelled");
            assert_eq!(view["status"], "succeeded", "{view}");
        } else {
            assert_eq!(deploy["status"], "failed", "control: {view}");
            assert_eq!(deploy["error"], "deadline_exceeded", "control: {view}");
            assert!(kinds.deploy.cancels().contains(&key), "control: cancelled");
            assert_eq!(view["status"], "failed", "control: {view}");
        }
    }
}

/// For a cancel (the `cancel` and `fail` labels share it): work that ended between the step's
/// last poll and the cancel is recorded as it ended, `succeeded` with its outputs (a replay copies
/// it), and nothing is cancelled; the run still ends canceled. Control: work still running is
/// cancelled and its attempt reads `canceled`.
#[tokio::test]
async fn work_that_ended_before_a_cancel_is_recorded_as_it_ended() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    for (slow, ended) in [(2, true), (1000, false)] {
        kinds.deploy.script(0, true, slow);
        let wf = f.save(&owner, &one_deploy()).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        f.cancel(&owner, &run).await.unwrap();
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "canceled", "{view}");
        let deploy = attempt(&view, "deploy", 1);
        let key = format!("{run}:deploy:1");
        if ended {
            assert_eq!(deploy["status"], "succeeded", "{view}");
            assert_eq!(
                deploy["outputs"]["address"], "https://app.example.org",
                "{view}"
            );
            assert!(!kinds.deploy.cancels().contains(&key), "not cancelled");
        } else {
            assert_eq!(deploy["status"], "canceled", "control: {view}");
            assert!(kinds.deploy.cancels().contains(&key), "control: cancelled");
        }
    }
}

/// For a child run: a `run_workflow` step whose child ended before the parent took its cancel
/// is recorded as the child ended, with its outputs (control: a child still running is cancelled
/// with the step, which reads `canceled`).
#[tokio::test]
async fn a_child_that_ended_before_its_parents_cancel_is_recorded_as_it_ended() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let leaf = f.save(&owner, &leaf_and_parent(None)).await.unwrap();
    let parent = f.save(&owner, &leaf_and_parent(Some(&leaf))).await.unwrap();
    for (slow, ended) in [(2, true), (1000, false)] {
        kinds.deploy.script(0, true, slow);
        let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
        finish(&h).await;
        let child = child_of(&h, &run).await;
        // The child's deploy is looked at again a second after it started; the parent's cancel
        // comes after that, so the child is driven (and ends, or not) before the parent takes it.
        h.advance(Duration::from_secs(2));
        f.cancel(&owner, &run).await.unwrap();
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "canceled", "{view}");
        let step = attempt(&view, "child", 1);
        if ended {
            assert_eq!(f.view(&child).await.unwrap()["status"], "succeeded");
            assert_eq!(step["status"], "succeeded", "{view}");
            assert_eq!(step["outputs"]["run"], child.as_str(), "{view}");
            assert_eq!(step["outputs"]["status"], "succeeded", "{view}");
        } else {
            assert_eq!(f.view(&child).await.unwrap()["status"], "canceled");
            assert_eq!(step["status"], "canceled", "control: {view}");
        }
    }
}

/// `test.work` is cancelled as an action's program is: by the run that follows it.
const WORK_SIGNALS: &[SignalSpec] = &[SignalSpec::internal(CANCEL)];

/// The program an action starts for a step and the step follows: it runs for an hour (then
/// answers an address), or until it is cancelled (its compensation ends it).
struct Work;

#[async_trait]
impl Program for Work {
    const KIND: &'static str = "test.work";
    type State = Value;

    fn spec(&self) -> Spec {
        Spec {
            on_cancel: Some("undo"),
            signals: WORK_SIGNALS,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut Value) -> StepResult {
        if cx.label() == "undo" {
            return Flow::done(&"undone");
        }
        if state.get("begun").is_none() {
            *state = json!({ "begun": true });
            return Ok(Flow::sleep(cx.now(), Duration::from_hours(1)));
        }
        Flow::done(&json!({ "address": "https://work.example.org" }))
    }
}

/// The action an action-run kind calls: it starts `test.work` for its `request_key`, recorded
/// with the key and its caller (`Starter::start_keyed`), and answers the program. Asked with
/// `unkeyed` it starts the program without recording the key (as an action that keeps its keys
/// elsewhere does); with `misnamed`, under another key of the same caller; asked with `answer` it
/// does its work at once and answers an address.
/// `drop_next` loses the next request before it reaches the work (nothing starts); `answer_with`
/// makes the next request answer a program that already runs instead of starting one ("a deploy
/// of this app is already running: here it is").
struct StartWork {
    starter: Starter,
    pool: sqlx::PgPool,
    calls: Mutex<usize>,
    drop_next: Mutex<bool>,
    answers: Mutex<Option<ProgramId>>,
}

impl StartWork {
    fn calls(&self) -> usize {
        *self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drop_next(&self) {
        *self
            .drop_next
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
    }

    fn answer_with(&self, program: &ProgramId) {
        *self.answers.lock().unwrap_or_else(PoisonError::into_inner) = Some(program.clone());
    }
}

#[async_trait]
impl Action for StartWork {
    fn name(&self) -> &'static str {
        "test.work"
    }

    fn description(&self) -> &'static str {
        "Starts the test work for a request key."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn permission(&self) -> &'static str {
        "test:run"
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        *self.calls.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        if std::mem::take(
            &mut *self
                .drop_next
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        ) {
            return Err(OneError::Upstream {
                service: "work".into(),
                message: "the request was lost".into(),
            });
        }
        if input.get("answer").is_some() {
            return Ok(json!({ "address": "https://work.example.org" }));
        }
        if let Some(running) = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Ok(json!({ "program": running.to_string() }));
        }
        let mut key = input["request_key"].as_str().unwrap_or_default().to_owned();
        if input.get("misnamed").is_some() {
            key.push_str(":elsewhere");
        }
        let options = StartOptions {
            workspace: Some(cx.workspace),
            created_by: cx.principal.account().map(|a| a.to_string()),
            on_conflict: None,
        };
        let mut tx = self.pool.begin().await.unwrap();
        let started = if input.get("unkeyed").is_some() {
            self.starter
                .start_kind(&mut tx, "test.work", None, json!({}), options)
                .await?
        } else {
            self.starter
                .start_keyed(
                    &mut tx,
                    "test.work",
                    None,
                    json!({}),
                    options,
                    Request {
                        key: &key,
                        by: &cx.principal,
                    },
                )
                .await?
        };
        tx.commit().await.unwrap();
        Ok(json!({ "program": started.id.to_string() }))
    }
}

/// Registers `test.work`, its action and three action kinds that run it: `deploy_action` follows
/// the program its action starts for the step's key and says so (`Follow::ProgramByKey`);
/// `deploy_unkeyed` follows a program its action starts without the key (`Follow::Program`);
/// `answer_action` takes its action's answer (`Follow::Answer`).
fn action_kind(h: &ProgramHarness, f: &Fixture) -> Arc<StartWork> {
    h.register(Work).unwrap();
    let action = Arc::new(StartWork {
        starter: Starter::new(&h.worker("test")),
        pool: h.pool().clone(),
        calls: Mutex::new(0),
        drop_next: Mutex::new(false),
        answers: Mutex::new(None),
    });
    f.actions().register([action.clone() as Arc<dyn Action>]);
    let spec = StepKindSpec {
        on: OnRule::Resource(&[]),
        outputs: ADDRESS,
        permission: "test:run",
        cancellable: true,
        ..StepKindSpec::new("deploy_action", "test", "deploy_action")
    };
    let runners = [
        (
            "deploy_action",
            Runner::Action {
                action: "test.work",
                input: |_| json!({}),
                follow: Follow::ProgramByKey,
                outputs: |answer| answer.as_object().cloned().unwrap_or_default(),
            },
        ),
        (
            "deploy_unkeyed",
            Runner::Action {
                action: "test.work",
                input: |_| json!({ "unkeyed": true }),
                follow: Follow::Program,
                outputs: |answer| answer.as_object().cloned().unwrap_or_default(),
            },
        ),
        (
            "answer_action",
            Runner::Action {
                action: "test.work",
                input: |_| json!({ "answer": true }),
                follow: Follow::Answer,
                outputs: |answer| answer.as_object().cloned().unwrap_or_default(),
            },
        ),
    ];
    for (id, runner) in runners {
        let spec = StepKindSpec {
            id,
            title: id,
            sentence: id,
            ..spec
        };
        assert!(f.steps().register(spec, runner).taken());
    }
    action
}

/// The program started for request key `key`, if any.
async fn keyed(h: &ProgramHarness, key: &str) -> Option<ProgramId> {
    let id: Option<String> =
        sqlx::query_scalar("SELECT id FROM one_program WHERE request_key = $1")
            .bind(key)
            .fetch_optional(h.pool())
            .await
            .unwrap();
    id.map(|id| ProgramId::parse(&id).unwrap())
}

/// An action kind's work whose start was lost is found by its request key (a gate before any
/// action kind registers). A deploy run by an action starts its program and the step's
/// transaction is lost; the run is cancelled: the program is found under the attempt's key,
/// read-only, and cancelled, the action is never asked again, and the run ends with
/// `work_may_still_run: false` once that program has ended. Control: an action whose request was
/// lost before it reached the work closes the attempt with nothing to cancel.
#[tokio::test]
async fn an_action_kinds_lost_start_is_found_by_its_request_key() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let work = action_kind(&h, &f);
    let owner = f.owner_principal();
    let mut h = h;
    let wf = f.save(&owner, &one_step("deploy_action")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    h.crash_at("call", Point::BeforeCommit);
    finish(&h).await;
    assert_eq!(work.calls(), 1, "the action ran");
    let program = keyed(&h, &format!("{run}:go:1"))
        .await
        .expect("its program was started for the attempt's key");
    f.cancel(&owner, &run).await.unwrap();
    h = h.restart();
    finish(&h).await;
    // Its program winds down after its cancel; the run says so until it is seen to have ended.
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["work_may_still_run"], true, "winding down: {view}");
    h.advance(Duration::from_secs(11));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(statuses(&view)["go"], "canceled", "{view}");
    assert_eq!(
        h.status(&program).await.unwrap(),
        Status::Canceled,
        "found and cancelled"
    );
    assert_eq!(work.calls(), 1, "the action is never asked again");
    assert!(
        !last_error(&view, "go").contains("could not be looked up"),
        "{view}"
    );
    assert_eq!(view["work_may_still_run"], false, "{view}");

    // Control: the request never reached the work.
    work.drop_next();
    let wf = f.save(&owner, &one_step("deploy_action")).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    h.crash_at("call", Point::BeforeCommit);
    finish(&h).await;
    assert_eq!(work.calls(), 2, "asked once");
    assert!(
        keyed(&h, &format!("{run}:go:1")).await.is_none(),
        "nothing started"
    );
    f.cancel(&owner, &run).await.unwrap();
    h = h.restart();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "control: {view}");
    assert_eq!(statuses(&view)["go"], "canceled", "control: {view}");
    assert_eq!(work.calls(), 2, "control: never asked again");
    assert_eq!(view["work_may_still_run"], false, "control: {view}");
}

/// Only an action that starts its program for the step's key
/// and says so (`Follow::ProgramByKey`) is looked up by that key. One that starts its program
/// another way, and one that answers at once (its work committed in its own transaction), cannot
/// tell what a lost start did: the cancelled attempt says its work could not be looked up and the
/// run says `work_may_still_run: true`, and the program the first started is not cancelled on a
/// guess. (A declared action whose program is found and cancelled, and one with nothing under its
/// key: `an_action_kinds_lost_start_is_found_by_its_request_key`.)
#[tokio::test]
async fn an_action_that_does_not_record_its_key_cannot_tell() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let work = action_kind(&h, &f);
    let owner = f.owner_principal();
    let mut h = h;
    for (kind, calls) in [("deploy_unkeyed", 1), ("answer_action", 2)] {
        let wf = f.save(&owner, &one_step(kind)).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        h.crash_at("call", Point::BeforeCommit);
        finish(&h).await;
        assert_eq!(work.calls(), calls, "{kind}: the action ran");
        f.cancel(&owner, &run).await.unwrap();
        h = h.restart();
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "canceled", "{kind}: {view}");
        assert!(
            last_error(&view, "go").contains("could not be looked up"),
            "{kind}: {view}"
        );
        assert_eq!(view["work_may_still_run"], true, "{kind}: {view}");
        assert_eq!(
            work.calls(),
            calls,
            "{kind}: the action is never asked again"
        );
    }
    let unkeyed: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE kind = 'test.work' AND request_key IS NULL",
    )
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert_eq!(unkeyed.len(), 1, "{unkeyed:?}");
    assert_ne!(
        h.status(&ProgramId::parse(&unkeyed[0]).unwrap())
            .await
            .unwrap(),
        Status::Canceled,
        "not cancelled on a guess"
    );
}

/// The control of the once-a-minute look: a member's step
/// passes the saver's look a minute after its start and keeps running, and the time of the look
/// moves on. The saver leaves just after that look: the polls of the next fifty seconds leave the
/// deploy running (they would look, and refuse, had the look kept the start's time); the poll a
/// minute after the passed look cancels it and refuses the run.
#[tokio::test]
async fn a_saver_look_that_passes_moves_the_next_look_on() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    kinds.deploy.script(0, true, 1000);
    let admin = f.member("admin").await.unwrap();
    let wf = f
        .save(&Fixture::person(admin), &one_step("deploy"))
        .await
        .unwrap();
    let owner = f.owner_principal();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    // Looked at when it started; the look a minute later passes too.
    for _ in 0..6 {
        h.advance(Duration::from_secs(10));
        finish(&h).await;
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(
        view["status"], "running",
        "the look a minute in passed: {view}"
    );
    assert_eq!(statuses(&view)["go"], "running", "{view}");
    f.remove(admin).await.unwrap();
    for _ in 0..5 {
        h.advance(Duration::from_secs(10));
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(
            view["status"], "running",
            "the next look is a minute after the last: {view}"
        );
        assert_eq!(statuses(&view)["go"], "running", "{view}");
    }
    assert!(kinds.deploy.cancels().is_empty());
    h.advance(Duration::from_secs(10));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(
        view["status"], "refused",
        "a minute after the look that passed: {view}"
    );
    assert_eq!(statuses(&view)["go"], "canceled", "{view}");
    assert_eq!(kinds.deploy.cancels(), vec![format!("{run}:go:1")]);
}

/// `test.pushed`: an event trigger whose events name an app (`{{trigger.app}}`). Its matcher
/// never fires: the tests start its runs as the trigger runner will (`Fixture::fire`).
struct Pushed;

impl TriggerMatch for Pushed {
    fn matches(&self, _filter: &Value, _event: &Event) -> Option<Fired> {
        None
    }
}

const PUSHED_FIELDS: &[Output] = &[Output {
    name: "app",
    kind: ValueKind::String,
    description: "The app the event names.",
}];

/// Registers `test.pushed`.
fn pushed(f: &Fixture) {
    let spec = TriggerKindSpec {
        fields: PUSHED_FIELDS,
        source: TriggerSource::Event {
            types: &["test.pushed"],
        },
        ..TriggerKindSpec::new("test.pushed", "test", "Pushed")
    };
    assert!(f.triggers().register(spec, Some(Arc::new(Pushed))).taken());
}

/// A parent started by `test.pushed` (or a webhook) that gives `child` its `app`: `value` is a
/// trigger field (`{{trigger.app}}`, `{{trigger.body.app}}`) or a literal.
fn triggered_handing(child: &str, trigger: &str, value: &str) -> Value {
    let mut doc = handing(child, value);
    doc["triggers"] = if trigger == "webhook" {
        json!([{ "kind": "webhook", "filter": { "fields": ["app"] } }])
    } else {
        json!([{ "kind": trigger }])
    };
    doc
}

/// What a trigger fills is chosen by nobody, a chooser with
/// no rights. A parent that hands a trigger field to a child input one of the child's steps acts
/// on is refused at save, whichever trigger fills it and although its saver may deploy
/// (`on.untrusted`). A child saved again after its parent to act on that input is refused when the
/// parent is next saved (`on.untrusted`), started by its trigger or by hand (`input_target`), and
/// when a run started before reaches the child (the step fails, nothing deploys). Control: a
/// literal value of the parent's saver runs the child's deploy.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "the save, start and run-time halves of one rule"
)]
async fn a_trigger_field_handed_to_a_childs_target_is_chosen_by_nobody() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    pushed(&f);
    let owner = f.owner_principal();
    let child = f.save(&owner, &one_deploy()).await.unwrap();
    // At save: an event's field and a webhook's, handed to the child's target.
    for (trigger, value) in [
        ("test.pushed", "{{trigger.app}}"),
        ("webhook", "{{trigger.body.app}}"),
    ] {
        let refused = f
            .save(&owner, &triggered_handing(&child, trigger, value))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("on.untrusted") && refused.to_string().contains("nobody"),
            "{trigger}: {refused}"
        );
    }
    // A webhook's body handed whole fills every input of the child, its target's too.
    let mut whole = triggered_handing(&child, "webhook", "res_app");
    whole["steps"]["child"]["with"]["inputs"] = json!("{{trigger.body}}");
    let refused = f.save(&owner, &whole).await.unwrap_err();
    assert!(
        refused.to_string().contains("on.untrusted") && refused.to_string().contains("nobody"),
        "whole: {refused}"
    );
    // The child acts on `app` only after the parent was saved, and after a run of it started.
    let mut idle = one_deploy();
    idle["steps"]["deploy"]["on"]["resource"] = json!("res_fixed");
    let late = f.save(&owner, &idle).await.unwrap();
    let mut parent_doc = triggered_handing(&late, "test.pushed", "{{trigger.app}}");
    parent_doc["steps"]["prep"] = json!({ "kind": "backup", "on": { "resource": "res_own" } });
    parent_doc["edges"] = json!([{ "from": "prep", "to": "child", "when": "success" }]);
    let parent = f.save(&owner, &parent_doc).await.unwrap();
    let (started_before, _) = f
        .fire(&parent, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    f.save_version(&owner, &late, &one_deploy()).await.unwrap();
    // The parent's next save.
    parent_doc["name"] = json!("Parent, saved again");
    let refused = f
        .save_version(&owner, &parent, &parent_doc)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("on.untrusted") && refused.to_string().contains("nobody"),
        "{refused}"
    );
    // Its next start, by its trigger or by hand.
    let refused = f
        .fire(&parent, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, OneError::Forbidden(_))
            && refused.to_string().contains("input_target")
            && refused.to_string().contains("nobody"),
        "{refused}"
    );
    let refused = f.run(&owner, &parent, &json!({})).await.unwrap_err();
    assert!(
        matches!(refused, OneError::Forbidden(_)) && refused.to_string().contains("input_target"),
        "{refused}"
    );
    // The run started before: refused when its child would start.
    finish(&h).await;
    let view = f.view(&started_before).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        last_error(&view, "child").contains("input_target")
            && last_error(&view, "child").contains("nobody"),
        "{view}"
    );
    assert_eq!(kinds.deploy.total(), 0, "nothing deployed");

    // Control: a literal value of the parent's saver, with the same trigger, runs the deploy.
    let literal = f
        .save(&owner, &triggered_handing(&child, "test.pushed", "res_app"))
        .await
        .unwrap();
    let (run, _) = f
        .fire(&literal, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(view["trigger"]["kind"], "test.pushed", "{view}");
    assert_eq!(
        kinds.deploy.total(),
        1,
        "the child deployed its literal target"
    );
}

/// `answer` (on a resource) hands on what it read (the resource's secret and the workspace's,
/// with a plain word); `tell` (on nothing) sends a notification from what it is given, as `notify`
/// does, keeps the `with` it was given and hands its title back as `echo`.
struct Handing {
    told: Mutex<Vec<Value>>,
}

#[async_trait]
impl StepRun for Handing {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let mut out = Map::new();
        if input.with.get("title").is_some() {
            self.told
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(input.with.clone());
            cx.emit(
                "notify.requested",
                json!({ "title": input.with["title"], "body": input.with["body"],
                        "href": input.with["href"], "kind": "workflow", "request_key": input.key }),
            );
            out.insert("told".into(), json!(1));
            out.insert("echo".into(), input.with["title"].clone());
        } else {
            out.insert(
                "body".into(),
                json!(format!(
                    "the tokens are {TEAM_SECRET} and {RESOURCE_SECRET}, plain-word"
                )),
            );
            out.insert("token".into(), json!(RESOURCE_SECRET));
        }
        Ok(Started::Done(out))
    }

    async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

const ANSWER_OUTPUTS: &[Output] = &[
    Output {
        name: "body",
        kind: ValueKind::String,
        description: "What it read.",
    },
    Output {
        name: "token",
        kind: ValueKind::String,
        description: "The value it read.",
    },
];

const TELL_OUTPUTS: &[Output] = &[
    Output {
        name: "told",
        kind: ValueKind::Number,
        description: "How many were told.",
    },
    Output {
        name: "echo",
        kind: ValueKind::String,
        description: "The title it was given.",
    },
];

/// What people see of a step's outputs and of what it sends
/// them goes through the run's filter (the workspace's secret values and those of every resource
/// the run's steps act on). A step on a resource hands on its resource's secret and the
/// workspace's; the run view shows its outputs without them (the plain word kept); the next step,
/// on nothing (whose own filter knows only the workspace's values), sends a notification from them
/// (title, body and link) that leaves without either, and its outputs on the run view echo neither;
/// that step itself was given the values as they were handed on (data passed between steps is
/// never filtered).
#[tokio::test]
async fn outputs_and_notifications_are_filtered_where_people_see_them() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    let handing = Arc::new(Handing {
        told: Mutex::new(Vec::new()),
    });
    for (id, on, outputs) in [
        ("answer", OnRule::Resource(&[]), ANSWER_OUTPUTS),
        ("tell", OnRule::None, TELL_OUTPUTS),
    ] {
        let spec = StepKindSpec {
            on,
            outputs,
            ..StepKindSpec::new(id, "test", id)
        };
        assert!(
            f.steps()
                .register(spec, Runner::Code(handing.clone()))
                .taken()
        );
    }
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Hand on",
                "inputs": { "app": { "type": "resource", "required": true } },
                "steps": {
                    "read": { "kind": "answer", "on": { "resource": "{{inputs.app}}" } },
                    "tell": { "kind": "tell", "with": {
                        "title": "{{steps.read.body}}",
                        "body": "said: {{steps.read.body}}",
                        "href": "/inbox?about={{steps.read.token}}"
                    } }
                },
                "edges": [{ "from": "read", "to": "tell", "when": "success" }]
            }),
        )
        .await
        .unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    for step in ["read", "tell"] {
        let shown = attempt(&view, step, 1)["outputs"].to_string();
        assert!(
            !shown.contains(TEAM_SECRET) && !shown.contains(RESOURCE_SECRET),
            "{step}: {shown}"
        );
        assert!(shown.contains("plain-word"), "control: {step}: {shown}");
    }
    let sent: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'notify.requested' AND data->>'request_key' = $1",
    )
    .bind(format!("{run}:tell:1"))
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    for field in ["title", "body", "href"] {
        let text = sent[0][field].as_str().unwrap_or_default();
        assert!(
            !text.contains(TEAM_SECRET) && !text.contains(RESOURCE_SECRET),
            "{field}: {text}"
        );
    }
    assert!(
        sent[0]["title"]
            .as_str()
            .is_some_and(|t| t.contains("plain-word")),
        "control: {sent:?}"
    );
    let told = handing.told.lock().unwrap().clone();
    assert_eq!(told.len(), 1);
    assert!(
        told[0]["title"]
            .as_str()
            .is_some_and(|t| t.contains(TEAM_SECRET) && t.contains(RESOURCE_SECRET)),
        "the next step reads what was handed on as it is: {told:?}"
    );
}

/// Registers `answer` (on a resource) and `tell` (on nothing), the kinds of [`Handing`].
fn handing_kinds(f: &Fixture) -> Arc<Handing> {
    let handing = Arc::new(Handing {
        told: Mutex::new(Vec::new()),
    });
    for (id, on, outputs) in [
        ("answer", OnRule::Resource(&[]), ANSWER_OUTPUTS),
        ("tell", OnRule::None, TELL_OUTPUTS),
    ] {
        let spec = StepKindSpec {
            on,
            outputs,
            ..StepKindSpec::new(id, "test", id)
        };
        assert!(
            f.steps()
                .register(spec, Runner::Code(handing.clone()))
                .taken()
        );
    }
    handing
}

/// Asserts that `text` (what people are shown) holds neither secret, and keeps the plain word.
fn hides_the_secrets(what: &str, text: &str) {
    assert!(
        !text.contains(TEAM_SECRET) && !text.contains(RESOURCE_SECRET),
        "{what}: {text}"
    );
    assert!(text.contains("plain-word"), "control: {what}: {text}");
}

/// A step kind on nothing that says its `said` and fails quoting it.
struct Parrot;

#[async_trait]
impl StepRun for Parrot {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let said = input.with["said"].as_str().unwrap_or_default().to_owned();
        cx.log(&format!("plain-word {said}"));
        Err(StepFault::Permanent(format!("plain-word {said}")))
    }

    async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

/// A child's step on no resource that logs and fails with
/// an input holding its parent's resource's secret shows it nowhere: not in its lines, its error,
/// the child's or the parent's reason, or any event of either run. Its lines, errors and reasons
/// go through the run's filter, which knows the resources of the runs above it (control: the
/// plain word is kept, and the step read the value as it was handed on).
#[tokio::test]
async fn a_childs_step_never_shows_its_parents_resource_secret() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    let _handing = handing_kinds(&f);
    assert!(
        f.steps()
            .register(
                StepKindSpec::new("parrot", "test", "parrot"),
                Runner::Code(Arc::new(Parrot))
            )
            .taken()
    );
    let owner = f.owner_principal();
    let child = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Says it",
                "inputs": { "said": { "type": "string", "required": true } },
                "steps": { "say": { "kind": "parrot", "with": { "said": "{{inputs.said}}" } } }
            }),
        )
        .await
        .unwrap();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Hands it down",
                "inputs": { "app": { "type": "resource", "required": true } },
                "steps": {
                    "read": { "kind": "answer", "on": { "resource": "{{inputs.app}}" } },
                    "hand": { "kind": "run_workflow", "with": {
                        "workflow": child, "inputs": { "said": "{{steps.read.token}}" }
                    } }
                },
                "edges": [{ "from": "read", "to": "hand", "when": "success" }]
            }),
        )
        .await
        .unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    for _ in 0..4 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let child_run: String = sqlx::query_scalar("SELECT id FROM p_flows.runs WHERE parent_run = $1")
        .bind(&run)
        .fetch_one(h.pool())
        .await
        .unwrap();
    let child_view = f.view(&child_run).await.unwrap();
    assert_eq!(child_view["status"], "failed", "{child_view}");
    let said = lines(&f, &child_run).await;
    assert!(!said.is_empty(), "{said:?}");
    for (step, line) in &said {
        hides_the_secrets(&format!("the child's line ({step})"), line);
    }
    hides_the_secrets("the child's step's error", &last_error(&child_view, "say"));
    for (who, shown) in [("child", &child_view), ("parent", &view)] {
        let reason = shown["reason"].as_str().unwrap_or("plain-word").to_owned();
        assert!(
            !reason.contains(RESOURCE_SECRET),
            "the {who}'s reason: {reason}"
        );
    }
    for id in [&run, &child_run] {
        let stored: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM p_flows.run_logs l WHERE l.run_id = $1 AND strpos(l.line, $2) > 0)
                  + (SELECT count(*) FROM p_flows.run_steps s WHERE s.run_id = $1
                        AND strpos(coalesce(s.error, ''), $2) > 0)
                  + (SELECT count(*) FROM p_flows.runs r WHERE r.id = $1
                        AND strpos(coalesce(r.reason, ''), $2) > 0)
                  + (SELECT count(*) FROM one_outbox o WHERE strpos(o.data::text, $1) > 0
                        AND strpos(o.data::text, $2) > 0)",
        )
        .bind(id)
        .bind(RESOURCE_SECRET)
        .fetch_one(h.pool())
        .await
        .unwrap();
        assert_eq!(stored, 0, "{id}: a line, error, reason or event holds it");
    }
}

/// An event's field that holds a workspace secret's value is shown through the run's
/// filter on the run view and the list; the stored field stays as it is, for the steps that read
/// it (control: a plain field is shown as it came).
#[tokio::test]
async fn a_trigger_field_holding_a_secret_is_never_shown() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Pushed",
                "triggers": [{ "kind": "test.pushed" }],
                "steps": { "free": { "kind": "talk_free" } }
            }),
        )
        .await
        .unwrap();
    let secret_field = format!("plain-word {TEAM_SECRET}");
    let (secret_run, _) = f
        .fire(&wf, "test.pushed", &json!({ "app": secret_field }))
        .await
        .unwrap();
    let (plain_run, _) = f
        .fire(&wf, "test.pushed", &json!({ "app": "plain-word only" }))
        .await
        .unwrap();
    for _ in 0..4 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    let view = f.view(&secret_run).await.unwrap();
    let field = view["trigger"]["fields"]["app"]
        .as_str()
        .unwrap_or_default();
    assert!(
        field.contains("plain-word") && !field.contains(TEAM_SECRET),
        "{view}"
    );
    let listed = f.list(&wf).await.unwrap();
    let runs = listed["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{listed}");
    assert!(!listed.to_string().contains(TEAM_SECRET), "{listed}");
    // Control: a plain field is shown as it came, on the view and the list.
    let plain = f.view(&plain_run).await.unwrap();
    assert_eq!(
        plain["trigger"]["fields"]["app"], "plain-word only",
        "{plain}"
    );
    assert!(
        runs.iter()
            .any(|r| r["trigger"]["fields"]["app"] == "plain-word only"),
        "{listed}"
    );
    let stored: Value = sqlx::query_scalar("SELECT trigger FROM p_flows.runs WHERE id = $1")
        .bind(&secret_run)
        .fetch_one(h.pool())
        .await
        .unwrap();
    assert_eq!(
        stored["fields"]["app"],
        secret_field.as_str(),
        "kept as it came"
    );
}

/// A workspace secret's value that is set again once the run that was handed it ended.
const REPLACED_SECRET: &str = "deploy-token-old-8w3j5c";

/// A run's trigger fields are shown as they were filtered when the
/// run was recorded. A run whose field holds a workspace secret's value ends; the secret is then
/// set again, with no run going, so no filter knows the old value: the view, the list and a
/// replay's view still hide it, and the copy stored beside the fields never held it. Control: the
/// plain word is shown, and the fields the steps read are kept as they came.
#[tokio::test]
async fn a_trigger_field_stays_hidden_once_its_secret_is_replaced() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    secrets.create("DEPLOY_TOKEN", REPLACED_SECRET);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Pushed",
                "triggers": [{ "kind": "test.pushed" }],
                "steps": { "free": { "kind": "talk_free" } }
            }),
        )
        .await
        .unwrap();
    let field = format!("plain-word {REPLACED_SECRET}");
    let (run, _) = f
        .fire(&wf, "test.pushed", &json!({ "app": field }))
        .await
        .unwrap();
    for _ in 0..4 {
        finish(&h).await;
        h.advance(Duration::from_secs(2));
    }
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    secrets.replace("DEPLOY_TOKEN", "deploy-token-new-3q6v1z");
    f.forget_log_filters();
    let view = f.view(&run).await.unwrap();
    let shown = view["trigger"]["fields"]["app"]
        .as_str()
        .unwrap_or_default();
    assert!(
        shown.contains("plain-word") && !shown.contains(REPLACED_SECRET),
        "{view}"
    );
    let listed = f.list(&wf).await.unwrap();
    assert!(!listed.to_string().contains(REPLACED_SECRET), "{listed}");
    assert!(
        listed["runs"][0]["trigger"]["fields"]["app"]
            .as_str()
            .is_some_and(|app| app.contains("plain-word")),
        "{listed}"
    );
    let replayed = f.replay(&owner, &run, Some("free"), false).await.unwrap();
    let again = replayed["run"].as_str().unwrap();
    let view = f.view(again).await.unwrap();
    assert!(!view.to_string().contains(REPLACED_SECRET), "{view}");
    let (stored, shown): (Value, Value) =
        sqlx::query_as("SELECT trigger, shown_trigger FROM p_flows.runs WHERE id = $1")
            .bind(&run)
            .fetch_one(h.pool())
            .await
            .unwrap();
    assert!(
        !shown.to_string().contains(REPLACED_SECRET),
        "stored copy {shown}"
    );
    assert_eq!(stored["fields"]["app"], field.as_str(), "kept as it came");
}

/// A workflow `test.pushed` starts, whose one step, `on_app`, acts on `res_app`.
fn pushed_on_the_app() -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Pushed on the app",
        "triggers": [{ "kind": "test.pushed" }],
        "steps": { "on_app": { "kind": "talk", "on": { "resource": "res_app" } } }
    })
}

/// `flows.runs.list` finds the targets of its page at once, in a
/// number of queries that does not grow with the page, and reads the values of the resources its
/// runs act on once. 200 runs an event started, whose step acts on `res_app` and whose field holds
/// the resource's secret, are listed with no filter and no target kept: finding their targets
/// makes 2 queries (the versions they ran, their workspaces' names; no step's outputs, which no
/// target names), as for a page of two, and `res_app`'s configuration
/// is resolved once. Control: neither page shows the secret, and both keep the field's plain
/// word.
#[tokio::test]
async fn a_list_of_runs_finds_their_targets_in_queries_that_do_not_grow_with_it() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &pushed_on_the_app()).await.unwrap();
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let (run, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    for _ in 0..6 {
        finish(&h).await;
        h.advance(Duration::from_secs(5));
    }
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    // 199 more runs as it ended (a run's id, and no dedupe key, of their own).
    sqlx::query(
        "INSERT INTO p_flows.runs
         SELECT (jsonb_populate_record(NULL::p_flows.runs,
                   to_jsonb(r) || jsonb_build_object('id', r.id || 'c' || g, 'dedupe_key', NULL))).*
           FROM p_flows.runs r, generate_series(1, 199) g WHERE r.id = $1",
    )
    .bind(&run)
    .execute(h.pool())
    .await
    .unwrap();
    let mut costs = Vec::new();
    for size in [2, 200] {
        f.forget_log_filters();
        let (resolves, queries) = (secrets.resolves(), f.target_queries());
        let listed = f.list_page(Some(&wf), size).await.unwrap();
        let runs = listed["runs"].as_array().map_or(0, Vec::len);
        assert_eq!(i64::try_from(runs).unwrap(), size, "{listed}");
        assert!(!listed.to_string().contains(RESOURCE_SECRET), "{listed}");
        assert!(
            listed["runs"][0]["trigger"]["fields"]["app"]
                .as_str()
                .is_some_and(|app| app.contains("plain-word")),
            "{listed}"
        );
        costs.push((
            size,
            secrets.resolves() - resolves,
            f.target_queries() - queries,
        ));
    }
    assert_eq!(
        costs,
        [(2, 1, 2), (200, 1, 2)],
        "(runs, resolves, target queries)"
    );
}

/// A list reads only the steps' outputs its runs' targets fill from.
/// Two runs an event started of a workflow whose one step acts on `res_app` (no placeholder names
/// a step) are listed with no target kept: their targets are found in 2 queries (the versions
/// they ran, their workspaces' names) and read no step's outputs (before: a third query, which
/// read every succeeded step's, 2 rows). Two runs of `pick` then `act_on`, acting on the resource
/// `pick` answers, read `pick`'s outputs alone, in 3 queries (before: `act`'s too, 4 rows).
/// Control: each page hides the resource's secret and keeps the field's plain word.
#[tokio::test]
async fn a_list_reads_only_the_step_outputs_its_runs_targets_name() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    picked_kinds(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let mut picked = picked_flow();
    picked["triggers"] = json!([{ "kind": "test.pushed" }]);
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let mut costs = Vec::new();
    for doc in [pushed_on_the_app(), picked] {
        let wf = f.save(&owner, &doc).await.unwrap();
        let mut fired = Vec::new();
        for _ in 0..2 {
            fired.push(f.fire(&wf, "test.pushed", &field).await.unwrap().0);
        }
        settle(&h).await;
        settle(&h).await;
        for run in &fired {
            let view = f.view(run).await.unwrap();
            assert_eq!(view["status"], "succeeded", "{view}");
        }
        f.forget_log_filters();
        let (queries, outputs) = (f.target_queries(), f.target_outputs());
        let listed = f.list(&wf).await.unwrap();
        assert_eq!(listed["runs"].as_array().map_or(0, Vec::len), 2, "{listed}");
        assert!(!listed.to_string().contains(RESOURCE_SECRET), "{listed}");
        for run in listed["runs"].as_array().into_iter().flatten() {
            assert!(
                run["trigger"]["fields"]["app"]
                    .as_str()
                    .is_some_and(|app| app.contains("plain-word")),
                "control: {listed}"
            );
        }
        costs.push((f.target_queries() - queries, f.target_outputs() - outputs));
    }
    assert_eq!(
        costs,
        [(2, 0), (3, 2)],
        "(target queries, steps' outputs read): on `res_app`, then `pick` then `act`"
    );
}

/// Runs every due program, the clock moving 5 s at a time, six times.
async fn settle(h: &ProgramHarness) {
    for _ in 0..6 {
        finish(h).await;
        h.advance(Duration::from_secs(5));
    }
}

/// A run id no run has.
const GONE_RUN: &str = "wfr_01M7AAAAAAAAAAAAAAAAAAAAAA";

/// `flows.runs.list` shows each run as `flows.runs.get` does, field by field, on one page:
/// two runs an event started, whose field holds `res_app`'s secret, the second's version gone
/// (filtered with the targets its attempts recorded); two replays of the first, the second's
/// original gone (it shows the copy of its trigger filtered as it was recorded); two parent runs
/// and their child runs, the second child's parent gone and its copy not kept (as for a run
/// recorded before runs kept one), so its fields are withheld. Each run is read cold on both. The
/// secret is hidden in both. Control: the field's plain word is shown, and the first child's
/// field, its parent's id, too.
#[tokio::test]
async fn a_list_shows_each_run_as_its_view_does() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    pushed(&f);
    chatty(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &pushed_on_the_app()).await.unwrap();
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let mut fired = Vec::new();
    for _ in 0..2 {
        fired.push(f.fire(&wf, "test.pushed", &field).await.unwrap().0);
    }
    settle(&h).await;
    let mut replays = Vec::new();
    for _ in 0..2 {
        let replayed = f
            .replay(&owner, &fired[0], Some("on_app"), false)
            .await
            .unwrap();
        replays.push(replayed["run"].as_str().unwrap().to_owned());
        settle(&h).await;
    }
    let child = f.save(&owner, &one_chatty()).await.unwrap();
    let parent = f.save(&owner, &handing(&child, "res_app")).await.unwrap();
    let mut children = Vec::new();
    for _ in 0..2 {
        let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
        settle(&h).await;
        children.push(child_of(&h, &run).await);
    }
    sqlx::query("UPDATE p_flows.runs SET version = version + 100 WHERE id = $1")
        .bind(&fired[1])
        .execute(h.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE p_flows.runs SET replay_of = $2 WHERE id = $1")
        .bind(&replays[1])
        .bind(GONE_RUN)
        .execute(h.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE p_flows.runs SET parent_run = $2, shown_trigger = NULL WHERE id = $1")
        .bind(&children[1])
        .bind(GONE_RUN)
        .execute(h.pool())
        .await
        .unwrap();
    f.forget_log_filters();
    let listed = f.list_page(None, 50).await.unwrap();
    let runs = listed["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 8, "{listed}");
    assert!(!listed.to_string().contains(RESOURCE_SECRET), "{listed}");
    for run in runs {
        let id = run["id"].as_str().unwrap();
        f.forget_log_filters();
        let mut view = f.view(id).await.unwrap();
        assert!(view.as_object_mut().unwrap().remove("steps").is_some());
        assert!(!view.to_string().contains(RESOURCE_SECRET), "{view}");
        assert_eq!(run, &view, "{id}");
    }
    let shown = |id: &str| {
        runs.iter()
            .find(|run| run["id"] == id)
            .map(|run| run["trigger"]["fields"].to_string())
            .unwrap_or_default()
    };
    for id in [&fired[0], &fired[1], &replays[0], &replays[1]] {
        assert!(shown(id).contains("plain-word"), "{id}: {listed}");
    }
    assert!(shown(&children[0]).contains("wfr_"), "control: {listed}");
    let withheld = shown(&children[1]);
    assert!(
        withheld.contains("withheld") && !withheld.contains("wfr_"),
        "{listed}"
    );
}

/// What is logged on this thread while the guard it answers lives, each event's fields written
/// out, a line each.
fn capture_log() -> (Arc<Mutex<String>>, tracing::subscriber::DefaultGuard) {
    use std::fmt::Write as _;
    struct Fields<'a>(&'a mut String);
    impl tracing::field::Visit for Fields<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
    struct Capture(Arc<Mutex<String>>);
    impl tracing::Subscriber for Capture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut text = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            event.record(&mut Fields(&mut text));
            text.push('\n');
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }
    let text = Arc::new(Mutex::new(String::new()));
    let guard = tracing::subscriber::set_default(Capture(Arc::clone(&text)));
    (text, guard)
}

/// A read for a page of runs that fails withholds what the runs waiting on it show, and the
/// list still answers. The workspaces' names cannot be read (their table is moved away): a run
/// whose version reads waits on them, and its fields are withheld (it keeps no copy of its trigger
/// filtered as it was recorded, as a run recorded before runs kept one); a run whose version is
/// gone is filtered with the targets its attempts recorded, waits on no name, and is shown
/// through them: its field hides the resource's secret and a value made one of its secrets once
/// the run ended, which the copy of its trigger recorded at its start does not hide (were it
/// withheld, that copy would be shown). A third run, which keeps that copy, waits on the names
/// too: it shows its copy, in the list and in its view, as when the values cannot be read now
/// (the ruling on its question 2: no member can make such a read fail).
/// The server's log names the read, and holds neither the secrets nor the field. Control: with
/// the table back, the first run is shown too.
#[tokio::test]
async fn a_failed_read_withholds_only_the_runs_waiting_on_it() {
    const SINCE: &str = "made-a-secret-since-t28r-5k2v8n";
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &pushed_on_the_app()).await.unwrap();
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET} {SINCE}") });
    let (waiting, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    let (gone, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    let kept = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let (copied, _) = f.fire(&wf, "test.pushed", &kept).await.unwrap();
    settle(&h).await;
    secrets.add_resource_secret("SINCE_TOKEN", SINCE);
    let copy: Option<Value> =
        sqlx::query_scalar("SELECT shown_trigger FROM p_flows.runs WHERE id = $1")
            .bind(&copied)
            .fetch_one(h.pool())
            .await
            .unwrap();
    let copy = copy.unwrap_or_default()["fields"].clone();
    assert!(
        copy["app"]
            .as_str()
            .is_some_and(|app| app.contains("plain-word") && !app.contains(RESOURCE_SECRET)),
        "control, the copy: {copy}"
    );
    sqlx::query("UPDATE p_flows.runs SET shown_trigger = NULL WHERE id = $1")
        .bind(&waiting)
        .execute(h.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE p_flows.runs SET version = version + 100 WHERE id = $1")
        .bind(&gone)
        .execute(h.pool())
        .await
        .unwrap();
    sqlx::query("ALTER TABLE one_workspaces RENAME TO one_workspaces_away")
        .execute(h.pool())
        .await
        .unwrap();
    f.forget_log_filters();
    let (log, guard) = capture_log();
    let listed = f.list(&wf).await;
    let viewed = f.view(&copied).await;
    drop(guard);
    sqlx::query("ALTER TABLE one_workspaces_away RENAME TO one_workspaces")
        .execute(h.pool())
        .await
        .unwrap();
    let (listed, viewed) = (listed.unwrap(), viewed.unwrap());
    let shown = |listed: &Value, id: &str| {
        listed["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|run| run["id"] == id))
            .map(|run| run["trigger"]["fields"].to_string())
            .unwrap_or_default()
    };
    let log = log.lock().unwrap_or_else(PoisonError::into_inner).clone();
    for secret in [RESOURCE_SECRET, SINCE] {
        assert!(!listed.to_string().contains(secret), "{secret}: {listed}");
    }
    assert_eq!(
        (
            shown(&listed, &waiting).contains("withheld"),
            shown(&listed, &waiting).contains("plain-word"),
            shown(&listed, &gone).contains("plain-word"),
        ),
        (true, false, true),
        "(waiting: withheld, its plain word; gone: its plain word) {listed}"
    );
    let listed_copy = listed["runs"]
        .as_array()
        .and_then(|runs| runs.iter().find(|run| run["id"] == copied.as_str()))
        .map(|run| run["trigger"]["fields"].clone());
    assert_eq!(
        (listed_copy.as_ref(), &viewed["trigger"]["fields"]),
        (Some(&copy), &copy),
        "the run keeping its copy shows it (listed, viewed) {listed} {viewed}"
    );
    assert_eq!(
        (
            log.contains("the names of the runs' workspaces"),
            log.contains(RESOURCE_SECRET) || log.contains(SINCE),
            log.contains("plain-word"),
        ),
        (true, false, false),
        "(the read named, the secrets, the field) {log}"
    );
    f.forget_log_filters();
    let again = f.list(&wf).await.unwrap();
    assert!(
        shown(&again, &waiting).contains("plain-word"),
        "control: {again}"
    );
    for secret in [RESOURCE_SECRET, SINCE] {
        assert!(!again.to_string().contains(secret), "{secret}: {again}");
    }
}

/// A child run's inputs, filled from its parent's outputs,
/// are shown through the parent's run filter. A parent step on a resource hands on its
/// resource's secret and the workspace's to a child run: the parent's view, the child's view and
/// the list of the child's runs hide both; so do what the child shows people itself (its outputs,
/// its notification), whose run filter knows the resources of the runs above it. The child's
/// step reads the values as they were handed on (control).
#[tokio::test]
async fn a_child_runs_inputs_are_shown_through_its_parents_filter() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    let handing = handing_kinds(&f);
    let owner = f.owner_principal();
    let child = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Told on",
                "inputs": { "said": { "type": "string", "required": true } },
                "steps": { "tell": { "kind": "tell", "with": {
                    "title": "{{inputs.said}}",
                    "body": "child: {{inputs.said}}",
                    "href": "/inbox"
                } } }
            }),
        )
        .await
        .unwrap();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Hand down",
                "inputs": { "app": { "type": "resource", "required": true } },
                "steps": {
                    "read": { "kind": "answer", "on": { "resource": "{{inputs.app}}" } },
                    "hand": { "kind": "run_workflow", "with": {
                        "workflow": child, "inputs": { "said": "{{steps.read.body}}" }
                    } }
                },
                "edges": [{ "from": "read", "to": "hand", "when": "success" }]
            }),
        )
        .await
        .unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    hides_the_secrets(
        "the parent's view",
        &attempt(&view, "read", 1)["outputs"].to_string(),
    );
    let child_run = attempt(&view, "hand", 1)["outputs"]["run"]
        .as_str()
        .unwrap()
        .to_owned();
    let child_view = f.view(&child_run).await.unwrap();
    assert_eq!(child_view["status"], "succeeded", "{child_view}");
    hides_the_secrets("the child's inputs", &child_view["inputs"].to_string());
    hides_the_secrets("the list", &f.list(&child).await.unwrap().to_string());
    hides_the_secrets(
        "the child's outputs",
        &attempt(&child_view, "tell", 1)["outputs"].to_string(),
    );
    let sent: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'notify.requested' AND data->>'request_key' = $1",
    )
    .bind(format!("{child_run}:tell:1"))
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    for field in ["title", "body"] {
        hides_the_secrets(
            &format!("the child's notification {field}"),
            sent[0][field].as_str().unwrap_or_default(),
        );
    }
    let told = handing.told.lock().unwrap().clone();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0]["title"]
            .as_str()
            .is_some_and(|t| t.contains(TEAM_SECRET) && t.contains(RESOURCE_SECRET)),
        "the child's step reads what was handed on as it is: {told:?}"
    );
}

/// `pick` (on nothing) answers which resource to act on; `act_on` acts on it, is still running at
/// its first look (right after it starts), and ends at the next one with what it read (its
/// resource's secret, with a plain word), telling people the same.
struct Picked {
    looks: Mutex<u32>,
}

#[async_trait]
impl StepRun for Picked {
    async fn start(&self, _cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        if input.on.is_none() {
            let mut out = Map::new();
            out.insert("app".into(), json!("res_app"));
            return Ok(Started::Done(out));
        }
        Ok(Started::Running {
            handle: json!({ "key": input.key }),
            poll_after: Duration::from_secs(1),
        })
    }

    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let looks = {
            let mut looks = self.looks.lock().unwrap_or_else(PoisonError::into_inner);
            *looks += 1;
            *looks
        };
        if looks < 2 {
            return Ok(Polled::Running {
                poll_after: Duration::from_secs(1),
            });
        }
        let said = format!("read {RESOURCE_SECRET}, plain-word");
        cx.emit(
            "notify.requested",
            json!({ "title": said, "body": said, "href": format!("/inbox?about={RESOURCE_SECRET}"),
                    "kind": "workflow", "request_key": handle["key"] }),
        );
        let mut out = Map::new();
        out.insert("body".into(), json!(said));
        Ok(Polled::Done(out))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

const PICK_OUTPUTS: &[Output] = &[Output {
    name: "app",
    kind: ValueKind::String,
    description: "The resource to act on.",
}];

const ACT_OUTPUTS: &[Output] = &[Output {
    name: "body",
    kind: ValueKind::String,
    description: "What it read.",
}];

/// The run's filter is never served from its cache without a
/// target filled since it was built. `pick` ends first (the run's filter is built then, before its
/// outputs are recorded, so `act`'s target from them is not filled yet); `act` acts on the
/// resource `pick` answered and ends on a poll a few seconds later, its outputs and its
/// notification holding that resource's secret: the shown copy, the run view, the notification
/// and every event of the run hide it (the plain word kept).
#[tokio::test]
async fn a_target_filled_from_outputs_is_in_the_filter_of_what_people_see() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    picked_kinds(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &picked_flow()).await.unwrap();
    let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(2));
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(attempt(&view, "act", 1)["status"], "succeeded", "{view}");
    let shown = attempt(&view, "act", 1)["outputs"].to_string();
    assert!(!shown.contains(RESOURCE_SECRET), "the run view: {shown}");
    assert!(shown.contains("plain-word"), "control: {shown}");
    let stored: Vec<Option<String>> =
        sqlx::query_scalar("SELECT shown_outputs::text FROM p_flows.run_steps WHERE run_id = $1")
            .bind(&run)
            .fetch_all(h.pool())
            .await
            .unwrap();
    for text in stored.iter().flatten() {
        assert!(!text.contains(RESOURCE_SECRET), "the shown copy: {text}");
    }
    let sent: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'notify.requested' AND data->>'request_key' = $1",
    )
    .bind(format!("{run}:act:1"))
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]["title"]
            .as_str()
            .is_some_and(|t| t.contains("plain-word")),
        "control: {sent:?}"
    );
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT data::text FROM one_outbox WHERE data::text LIKE '%' || $1 || '%'",
    )
    .bind(&run)
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert!(!events.is_empty());
    for event in events {
        assert!(!event.contains(RESOURCE_SECRET), "an event: {event}");
    }
}

/// Registers `pick` and `act_on`, the kinds of [`Picked`].
fn picked_kinds(f: &Fixture) {
    let picked = Arc::new(Picked {
        looks: Mutex::new(0),
    });
    for (id, on, outputs) in [
        ("pick", OnRule::None, PICK_OUTPUTS),
        ("act_on", OnRule::Resource(&[]), ACT_OUTPUTS),
    ] {
        let spec = StepKindSpec {
            on,
            outputs,
            ..StepKindSpec::new(id, "test", id)
        };
        assert!(
            f.steps()
                .register(spec, Runner::Code(picked.clone()))
                .taken()
        );
    }
}

/// `pick` answers which resource `act` acts on.
fn picked_flow() -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Picked",
        "steps": {
            "pick": { "kind": "pick" },
            "act": { "kind": "act_on", "on": { "resource": "{{steps.pick.app}}" } }
        },
        "edges": [{ "from": "pick", "to": "act", "when": "success" }]
    })
}

/// What a kind tells people while a cancel looks at its work
/// is written with the attempt's end, in its transaction. `act` is running when the run is
/// cancelled; the cancel's look finds its work ended, telling people what it read: the attempt is
/// recorded `succeeded` and its notification is in the outbox once, through the run's filter
/// (its resource's secret hidden, the plain word kept).
#[tokio::test]
async fn what_a_kind_tells_while_a_cancel_looks_is_written() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let _talk = talkers(&f);
    picked_kinds(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &picked_flow()).await.unwrap();
    let (run, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(attempt(&view, "act", 1)["status"], "running", "{view}");
    f.cancel(&owner, &run).await.unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(attempt(&view, "act", 1)["status"], "succeeded", "{view}");
    let sent: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'notify.requested' AND data->>'request_key' = $1",
    )
    .bind(format!("{run}:act:1"))
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert_eq!(
        sent.len(),
        1,
        "the notification of the step's last look: {sent:?}"
    );
    for field in ["title", "body", "href"] {
        let text = sent[0][field].as_str().unwrap_or_default();
        assert!(!text.contains(RESOURCE_SECRET), "{field}: {text}");
    }
    assert!(
        sent[0]["title"]
            .as_str()
            .is_some_and(|t| t.contains("plain-word")),
        "control: {sent:?}"
    );
}

/// `child` with one `shout` step given `with`, taking a string `app`.
fn shouting(with: &Value) -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Shout",
        "inputs": { "app": { "type": "string", "required": true } },
        "settings": { "hosts": ["hooks.example.org"] },
        "steps": { "shout": { "kind": "shout", "with": with } }
    })
}

/// What a trigger fills may reach a parameter a child's step only
/// shows (`StepKindSpec::data`: a title, a body), whichever trigger fills it; the run reaches the
/// child's step with it. It stays out of reach of whom the step tells, where it links, the address
/// it calls (a host's path), and of course its target (its own test): those parents are refused
/// at save (`on.untrusted`, nobody). Without `data`, the same title is refused (control: `notify`
/// in these tests declares none).
#[tokio::test]
async fn a_trigger_value_may_fill_what_a_childs_step_only_shows() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    pushed(&f);
    let spec = StepKindSpec {
        permission: "test:run",
        data: &["/title", "/body"],
        hosts: &["/url"],
        ..StepKindSpec::new("shout", "test", "shout")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(kinds.notify.clone()))
            .taken()
    );
    let owner = f.owner_principal();
    let shows = f
        .save(
            &owner,
            &shouting(&json!({ "title": "{{inputs.app}}", "body": "pushed {{inputs.app}}" })),
        )
        .await
        .unwrap();
    for (trigger, value) in [
        ("test.pushed", "{{trigger.app}}"),
        ("webhook", "{{trigger.body.app}}"),
    ] {
        f.save(&owner, &triggered_handing(&shows, trigger, value))
            .await
            .unwrap_or_else(|e| panic!("{trigger}: a title and a body are data: {e}"));
    }
    let parent = f
        .save(
            &owner,
            &triggered_handing(&shows, "test.pushed", "{{trigger.app}}"),
        )
        .await
        .unwrap();
    let (run, _) = f
        .fire(&parent, "test.pushed", &json!({ "app": "pushed-text" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    let given = kinds.notify.inputs();
    assert_eq!(given.len(), 1, "{given:?}");
    assert_eq!(given[0].1["title"], "pushed-text", "{given:?}");

    for with in [
        json!({ "title": "fixed", "href": "{{inputs.app}}" }),
        json!({ "title": "fixed", "url": "https://hooks.example.org/{{inputs.app}}" }),
        json!({ "title": "fixed", "to": { "accounts": ["{{inputs.app}}"] } }),
    ] {
        let child = f.save(&owner, &shouting(&with)).await.unwrap();
        let refused = f
            .save(
                &owner,
                &triggered_handing(&child, "test.pushed", "{{trigger.app}}"),
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("on.untrusted") && refused.to_string().contains("nobody"),
            "{with}: {refused}"
        );
    }
    // Control: the tests' `notify` declares no data, so its title stays out of reach.
    let mut plain = shouting(&json!({ "title": "{{inputs.app}}" }));
    plain["steps"]["shout"]["kind"] = json!("notify");
    let plain = f.save(&owner, &plain).await.unwrap();
    let refused = f
        .save(
            &owner,
            &triggered_handing(&plain, "test.pushed", "{{trigger.app}}"),
        )
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("on.untrusted"),
        "control: {refused}"
    );
}

/// A failure the cancel's look sees is recorded as
/// it ended, `failed` with its reason, and fires nothing: the run is ending, so no retry starts and
/// the `failure` edge to the rollback does not run (a cancel never starts work); the run ends
/// canceled. Control: the same failure seen by the step's own poll fires the edge.
#[tokio::test]
async fn a_failure_a_cancel_sees_fires_no_edge() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let mut doc = one_deploy();
    doc["steps"]["undo"] = json!({ "kind": "rollback", "on": { "resource": "{{inputs.app}}" } });
    doc["edges"] = json!([{ "from": "deploy", "to": "undo", "when": "failure" }]);
    for cancelled in [true, false] {
        // Its first look finds it running, the next one failed for good.
        kinds.deploy.script(1, false, 2);
        let wf = f.save(&owner, &doc).await.unwrap();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        let rolled_back = kinds.rollback.total();
        if cancelled {
            f.cancel(&owner, &run).await.unwrap();
        } else {
            h.advance(Duration::from_secs(2));
        }
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        let deploy = attempt(&view, "deploy", 1);
        assert_eq!(deploy["status"], "failed", "{view}");
        assert!(attempt(&view, "deploy", 2).is_null(), "no retry: {view}");
        if cancelled {
            assert_eq!(view["status"], "canceled", "{view}");
            assert_eq!(kinds.rollback.total(), rolled_back, "no rollback: {view}");
            assert!(
                !kinds.deploy.cancels().contains(&format!("{run}:deploy:1")),
                "its work had ended: nothing to cancel"
            );
        } else {
            assert_eq!(statuses(&view)["undo"], "succeeded", "control: {view}");
            assert_eq!(kinds.rollback.total(), rolled_back + 1, "control");
        }
    }
}

/// The exemption for `run_workflow`'s inputs (they are
/// data) never lets a trigger's value through a chain. A parent hands a value its trigger filled
/// to a child, whose own `run_workflow` hands it on to a grandchild whose step acts on it: refused
/// at the parent's save (`on.untrusted`, nobody). With the grandchild aimed at it only after the
/// parent was saved and a run of it started: the parent's next start is refused, and the run
/// started before is refused when the grandchild would start (the child's step fails, nothing
/// deploys). Control: the same chain with a literal value of the parent's saver runs the
/// grandchild's deploy.
#[tokio::test]
async fn a_trigger_value_handed_down_two_levels_is_chosen_by_nobody() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    pushed(&f);
    let owner = f.owner_principal();
    let grandchild = f.save(&owner, &one_deploy()).await.unwrap();
    let child = f
        .save(&owner, &handing(&grandchild, "{{inputs.app}}"))
        .await
        .unwrap();
    let refused = f
        .save(
            &owner,
            &triggered_handing(&child, "test.pushed", "{{trigger.app}}"),
        )
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("on.untrusted") && refused.to_string().contains("nobody"),
        "at the parent's save: {refused}"
    );

    // The grandchild acts on `app` only after the parent was saved, and after a run of it started.
    let mut idle = one_deploy();
    idle["steps"]["deploy"]["on"]["resource"] = json!("res_fixed");
    let late = f.save(&owner, &idle).await.unwrap();
    // Each saver's saved limits hold the deploy's permission (a step of their own needs it),
    // so only nobody is left to refuse what the trigger filled.
    let prepared = |mut doc: Value| {
        doc["steps"]["prep"] = json!({ "kind": "backup", "on": { "resource": "res_own" } });
        doc["edges"] = json!([{ "from": "prep", "to": "child", "when": "success" }]);
        doc
    };
    let middle = f
        .save(&owner, &prepared(handing(&late, "{{inputs.app}}")))
        .await
        .unwrap();
    let parent = f
        .save(
            &owner,
            &prepared(triggered_handing(&middle, "test.pushed", "{{trigger.app}}")),
        )
        .await
        .unwrap();
    let (started_before, _) = f
        .fire(&parent, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    f.save_version(&owner, &late, &one_deploy()).await.unwrap();
    let refused = f
        .fire(&parent, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, OneError::Forbidden(_))
            && refused.to_string().contains("input_target")
            && refused.to_string().contains("nobody"),
        "the parent's next start: {refused}"
    );
    finish(&h).await;
    let view = f.view(&started_before).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    let middle_run = child_of(&h, &started_before).await;
    let middle_view = f.view(&middle_run).await.unwrap();
    assert!(
        last_error(&middle_view, "child").contains("input_target")
            && last_error(&middle_view, "child").contains("nobody"),
        "the grandchild's start: {middle_view}"
    );
    assert_eq!(kinds.deploy.total(), 0, "nothing deployed");

    // Control: a literal value of the parent's saver, down the same chain, runs the deploy.
    let literal = f
        .save(&owner, &triggered_handing(&child, "test.pushed", "res_app"))
        .await
        .unwrap();
    let (run, _) = f
        .fire(&literal, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "control: {view}");
    assert_eq!(kinds.deploy.total(), 1, "control: the grandchild deployed");
    assert_eq!(
        kinds.deploy.inputs().len(),
        1,
        "control: {:?}",
        kinds.deploy.inputs()
    );
}

/// A kind that declares `Follow::ProgramByKey` is held to it.
/// `deploy_liar` declares it, but its action starts its program without the key: its step fails
/// for good right after the start, saying that the action did not record its key (no retry,
/// although it may be tried three times). The program it started under no key is never signalled
/// (nothing tells it from one a pipeline or another run
/// started; before, it was asked to stop). `deploy_misnamed` declares it too, but its action
/// starts its program under another key of the same run: that program is the run's own and is
/// asked to stop. Control: `deploy_action`, whose action starts its program with `start_keyed`
/// for the step's key, runs to its end.
#[tokio::test]
async fn an_action_that_does_not_keep_its_key_promise_fails_its_step() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let work = action_kind(&h, &f);
    let liars = [
        (
            "deploy_liar",
            Runner::Action {
                action: "test.work",
                input: |_| json!({ "unkeyed": true }),
                follow: Follow::ProgramByKey,
                outputs: |answer| answer.as_object().cloned().unwrap_or_default(),
            },
        ),
        (
            "deploy_misnamed",
            Runner::Action {
                action: "test.work",
                input: |_| json!({ "misnamed": true }),
                follow: Follow::ProgramByKey,
                outputs: |answer| answer.as_object().cloned().unwrap_or_default(),
            },
        ),
    ];
    for (id, runner) in liars {
        let spec = StepKindSpec {
            on: OnRule::Resource(&[]),
            outputs: ADDRESS,
            permission: "test:run",
            cancellable: true,
            ..StepKindSpec::new(id, "test", id)
        };
        assert!(f.steps().register(spec, runner).taken());
    }
    let owner = f.owner_principal();
    for (kind, kept) in [
        ("deploy_liar", false),
        ("deploy_misnamed", false),
        ("deploy_action", true),
    ] {
        let mut doc = one_step(kind);
        doc["steps"]["go"]["retry"] = json!({ "attempts": 3, "backoff": "1s" });
        // Its program works for an hour: past the kind's default timeout.
        doc["steps"]["go"]["timeout"] = json!("2h");
        let wf = f.save(&owner, &doc).await.unwrap();
        let calls = work.calls();
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        h.advance(Duration::from_secs(5));
        finish(&h).await;
        assert_eq!(work.calls(), calls + 1, "{kind}: its action ran once");
        let started: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT id, request_key FROM one_program WHERE kind = 'test.work' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_all(h.pool())
        .await
        .unwrap();
        let program = ProgramId::parse(&started[0].0).unwrap();
        let view = f.view(&run).await.unwrap();
        if kept {
            assert_eq!(started[0].1, Some(format!("{run}:go:1")), "control");
            assert_eq!(view["status"], "running", "control: {view}");
            h.advance(Duration::from_hours(1));
            finish(&h).await;
            // The run's poll may come due before the program's last step: one more poll.
            h.advance(Duration::from_secs(5));
            finish(&h).await;
            let ended = h.status(&program).await.unwrap();
            let view = f.view(&run).await.unwrap();
            assert_eq!(
                (view["status"].as_str(), ended),
                (Some("succeeded"), Status::Succeeded),
                "control: {view}"
            );
            assert_eq!(
                attempt(&view, "go", 1)["outputs"]["address"],
                "https://work.example.org",
                "control: {view}"
            );
            assert_eq!(h.status(&program).await.unwrap(), Status::Succeeded);
        } else {
            assert_eq!(view["status"], "failed", "{kind}: {view}");
            let error = last_error(&view, "go");
            assert!(
                error.contains("did not record its request key"),
                "{kind}: {view}"
            );
            assert!(
                attempt(&view, "go", 2).is_null(),
                "{kind}: for good: {view}"
            );
            let status = h.status(&program).await.unwrap();
            if kind == "deploy_liar" {
                assert_eq!(started[0].1, None, "started without its key");
                assert!(
                    error.contains("it answered a program not started under the step's key")
                        && error.contains("keeps running")
                        && !error.contains("asked to stop"),
                    "{kind}: {view}"
                );
                assert!(
                    !status.is_final(),
                    "the program it started without a key keeps running: {status:?}"
                );
            } else {
                assert_eq!(
                    started[0].1,
                    Some(format!("{run}:go:1:elsewhere")),
                    "started under another key of the run"
                );
                assert!(error.contains("asked to stop"), "{kind}: {view}");
                assert_eq!(
                    status,
                    Status::Canceled,
                    "the program it started under another key of the run was stopped"
                );
            }
        }
    }
}

/// The check stops only a program that is the step's own. An action
/// that answers a program already running ("a deploy of this app is already running: here it is")
/// finds nothing under the step's key; the step fails for good, saying that the action answered a
/// program not started under the step's key, which keeps running (was "this step
/// did not start", which a liar's own program belies), and that program is never signalled: one
/// another run started for its own step's key, and one a person (not the saver) started without
/// a key. A program with no key is never the run's own,
/// whoever started it: one with no key and no creator (a pipeline's), and one another run of the
/// same saver started without a key, keep running too (before, both were asked to stop). Control:
/// the program a liar started under another key of the same run is asked to stop
/// (`an_action_that_does_not_keep_its_key_promise_fails_its_step`).
#[tokio::test]
async fn an_action_that_answers_a_program_it_did_not_start_never_stops_it() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let work = action_kind(&h, &f);
    let owner = f.owner_principal();
    let mut doc = one_step("deploy_action");
    // Its program works for an hour: past the kind's default timeout.
    doc["steps"]["go"]["timeout"] = json!("2h");
    let wf = f.save(&owner, &doc).await.unwrap();
    // Another run's program, started for that run's own step's key (of another workflow: a run of
    // this one would queue behind it).
    doc["name"] = json!("Theirs");
    let other = f.save(&owner, &doc).await.unwrap();
    let (theirs, _) = f
        .run(&owner, &other, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(5));
    finish(&h).await;
    let other_run = keyed(&h, &format!("{theirs}:go:1")).await.unwrap();
    // Another run of the same saver, whose action started its program without a key.
    let mut unkeyed = one_step("deploy_unkeyed");
    unkeyed["steps"]["go"]["timeout"] = json!("2h");
    let unkeyed = f.save(&owner, &unkeyed).await.unwrap();
    let (sibling, _) = f
        .run(&owner, &unkeyed, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    h.advance(Duration::from_secs(5));
    finish(&h).await;
    let siblings: String = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE kind = 'test.work' AND request_key IS NULL
          ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(h.pool())
    .await
    .unwrap();
    let siblings = ProgramId::parse(&siblings).unwrap();
    let creator: Option<String> =
        sqlx::query_scalar("SELECT created_by FROM one_program WHERE id = $1")
            .bind(siblings.as_str())
            .fetch_one(h.pool())
            .await
            .unwrap();
    assert_eq!(
        creator,
        owner.account().map(|a| a.to_string()),
        "started as the saver"
    );
    assert_eq!(f.view(&sibling).await.unwrap()["status"], "running");
    // A pipeline's program: no key, no creator.
    let mut tx = h.pool().begin().await.unwrap();
    let pipelines = work
        .starter
        .start_kind(
            &mut tx,
            "test.work",
            None,
            json!({}),
            StartOptions {
                workspace: Some(f.workspace),
                created_by: None,
                on_conflict: None,
            },
        )
        .await
        .unwrap()
        .id;
    tx.commit().await.unwrap();
    // A person's program, started without a key.
    let member = f.member("admin").await.unwrap();
    let mut tx = h.pool().begin().await.unwrap();
    let persons = work
        .starter
        .start_kind(
            &mut tx,
            "test.work",
            None,
            json!({}),
            StartOptions {
                workspace: Some(f.workspace),
                created_by: Some(member.to_string()),
                on_conflict: None,
            },
        )
        .await
        .unwrap()
        .id;
    tx.commit().await.unwrap();
    let (mut stopped, mut told) = (Vec::new(), Vec::new());
    for (case, program) in [
        ("a pipeline's (no key, no creator)", pipelines),
        ("the same saver's other run's (no key)", siblings),
        ("another run's", other_run),
        ("a person's", persons),
    ] {
        work.answer_with(&program);
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        h.advance(Duration::from_secs(5));
        finish(&h).await;
        let view = f.view(&run).await.unwrap();
        assert_eq!(view["status"], "failed", "{case}: {view}");
        let error = last_error(&view, "go");
        let status = h.status(&program).await.unwrap();
        if status.is_final() {
            stopped.push(format!("{case} program: {status:?} ({error})"));
        }
        if !(error.contains("it answered a program not started under the step's key")
            && error.contains("keeps running")
            && !error.contains("asked to stop"))
        {
            told.push(format!("{case}: {error}"));
        }
        assert!(
            attempt(&view, "go", 2).is_null(),
            "{case}: for good: {view}"
        );
    }
    assert!(stopped.is_empty(), "each keeps running: {stopped:#?}");
    assert!(told.is_empty(), "each step says so: {told:#?}");
    for other in [&theirs, &sibling] {
        assert_eq!(
            f.view(other).await.unwrap()["status"],
            "running",
            "the other runs are untouched"
        );
    }
}

/// `relay`: gives back the `text` it was given as `echo`, an output it declares it carries,
/// and makes `made` of its own.
struct Relay;

#[async_trait]
impl StepRun for Relay {
    async fn start(&self, _cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let mut out = Map::new();
        out.insert(
            "echo".into(),
            input.with.get("text").cloned().unwrap_or(Value::Null),
        );
        out.insert("made".into(), json!("res_made"));
        Ok(Started::Done(out))
    }

    async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

const RELAY_OUTPUTS: &[Output] = &[
    Output {
        name: "echo",
        kind: ValueKind::String,
        description: "The text it was given.",
    },
    Output {
        name: "made",
        kind: ValueKind::String,
        description: "What it made.",
    },
];

/// A parent started by `test.pushed`: `relay` is given `text`, and the child run is given
/// `{{steps.relay.<output>}}` as its `app`. Its `prep` step on a resource of its own needs the
/// deploy's permission, so the saver's saved limits hold it and only nobody is left to refuse
/// what the trigger filled.
fn relayed(child: &str, text: &str, output: &str) -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Relayed",
        "triggers": [{ "kind": "test.pushed" }],
        "steps": {
            "prep": { "kind": "backup", "on": { "resource": "res_own" } },
            "relay": { "kind": "relay", "with": { "text": text } },
            "child": { "kind": "run_workflow", "with": {
                "workflow": child, "inputs": { "app": format!("{{{{steps.relay.{output}}}}}") }
            } }
        },
        "edges": [
            { "from": "prep", "to": "relay", "when": "success" },
            { "from": "relay", "to": "child", "when": "success" }
        ]
    })
}

/// A trigger's value an earlier step gives back through an
/// output its kind declares it carries is still chosen by nobody. A parent's `relay` step is given
/// `{{trigger.app}}`, and the parent hands `{{steps.relay.echo}}` to a child whose deploy acts on
/// it: refused at the parent's save (`on.untrusted`, nobody), while `{{steps.relay.made}}` (what
/// the kind computes) saves. With the child aimed at it only after the parent was saved and a run
/// of it started: the parent's next start is refused, and the run started before fails when the
/// child would start (nothing deploys). Control: `relay` given a literal of the saver's, down the
/// same steps, runs the child's deploy.
#[tokio::test]
async fn a_trigger_value_a_step_gives_back_is_still_chosen_by_nobody() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    pushed(&f);
    let spec = StepKindSpec {
        on: OnRule::None,
        outputs: RELAY_OUTPUTS,
        carries: &["echo"],
        ..StepKindSpec::new("relay", "test", "relay")
    };
    assert!(
        f.steps()
            .register(spec, Runner::Code(Arc::new(Relay)))
            .taken()
    );
    let owner = f.owner_principal();
    let child = f.save(&owner, &one_deploy()).await.unwrap();
    let refused = f
        .save(&owner, &relayed(&child, "{{trigger.app}}", "echo"))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("on.untrusted") && refused.to_string().contains("nobody"),
        "at the parent's save: {refused}"
    );
    f.save(&owner, &relayed(&child, "{{trigger.app}}", "made"))
        .await
        .expect("what relay makes is its own");

    // The child acts on `app` only after the parent was saved, and after a run of it started.
    let mut idle = one_deploy();
    idle["steps"]["deploy"]["on"]["resource"] = json!("res_fixed");
    let late = f.save(&owner, &idle).await.unwrap();
    let parent = f
        .save(&owner, &relayed(&late, "{{trigger.app}}", "echo"))
        .await
        .unwrap();
    let (started_before, _) = f
        .fire(&parent, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    f.save_version(&owner, &late, &one_deploy()).await.unwrap();
    let refused = f
        .fire(&parent, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, OneError::Forbidden(_))
            && refused.to_string().contains("input_target")
            && refused.to_string().contains("nobody"),
        "the parent's next start: {refused}"
    );
    finish(&h).await;
    let view = f.view(&started_before).await.unwrap();
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        last_error(&view, "child").contains("input_target")
            && last_error(&view, "child").contains("nobody"),
        "the child's start: {view}"
    );
    assert_eq!(kinds.deploy.total(), 0, "nothing deployed");

    // Control: relay given a literal of the saver's, down the same steps, runs the deploy.
    let literal = f
        .save(&owner, &relayed(&child, "res_app", "echo"))
        .await
        .unwrap();
    let (run, _) = f
        .fire(&literal, "test.pushed", &json!({ "app": "res_prod" }))
        .await
        .unwrap();
    finish(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "control: {view}");
    assert_eq!(kinds.deploy.total(), 1, "control: the child deployed");
}

/// `chatty`: on a resource, needs no permission, and tells people something on every poll
/// but the first, which comes right after its start (a `notify.requested`, so the run's filter is
/// read each time), until its fourth, when it ends with `said`.
struct Chatty {
    polls: Mutex<BTreeMap<String, u32>>,
}

#[async_trait]
impl StepRun for Chatty {
    async fn start(&self, _cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        Ok(Started::Running {
            handle: json!({ "key": input.key }),
            poll_after: Duration::from_secs(1),
        })
    }

    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let key = handle["key"].as_str().unwrap_or_default().to_owned();
        let mut polls = self.polls.lock().unwrap_or_else(PoisonError::into_inner);
        let seen = polls.entry(key.clone()).or_default();
        *seen += 1;
        if *seen > 1 {
            cx.emit(
                "notify.requested",
                json!({ "request_key": key, "title": "plain-word" }),
            );
        }
        if *seen >= 4 {
            let mut out = Map::new();
            out.insert("said".into(), json!("plain-word"));
            return Ok(Polled::Done(out));
        }
        Ok(Polled::Running {
            poll_after: Duration::from_secs(1),
        })
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

const CHATTY_OUTPUTS: &[Output] = &[Output {
    name: "said",
    kind: ValueKind::String,
    description: "What it said.",
}];

/// Registers `chatty`.
fn chatty(f: &Fixture) {
    let spec = StepKindSpec {
        on: OnRule::Resource(&[]),
        outputs: CHATTY_OUTPUTS,
        ..StepKindSpec::new("chatty", "test", "chatty")
    };
    let run = Arc::new(Chatty {
        polls: Mutex::new(BTreeMap::new()),
    });
    assert!(f.steps().register(spec, Runner::Code(run)).taken());
}

/// One `chatty` step, `go`, on `inputs.app`.
fn one_chatty() -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Chatty",
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": { "go": { "kind": "chatty", "on": { "resource": "{{inputs.app}}" } } }
    })
}

/// A run's targets are found only when they are not
/// kept. A grandchild run's step tells people something on its polls, so each reads the run's
/// filter: the first finds the run's targets (its own and those of the two runs above it: 2
/// queries, and a level at a time for the runs above, as a page of runs reads them: the child's
/// row, version and workspace's name, then the parent's row and version, 5, no step's outputs,
/// which no target names; before, 4 for each run above; the control that the count counts), the
/// next, cached, makes none.
#[tokio::test]
async fn a_cached_poll_finds_no_runs_targets() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    chatty(&f);
    let owner = f.owner_principal();
    let grandchild = f.save(&owner, &one_chatty()).await.unwrap();
    let child = f
        .save(&owner, &handing(&grandchild, "{{inputs.app}}"))
        .await
        .unwrap();
    let parent = f.save(&owner, &handing(&child, "res_app")).await.unwrap();
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    // The start, and the first poll right after it, which tells nobody anything.
    finish(&h).await;
    let before = f.target_queries();
    h.advance(Duration::from_secs(1));
    finish(&h).await;
    let first = f.target_queries();
    assert_eq!(
        first - before,
        2 + 3 + 2,
        "control: the first poll finds them"
    );
    h.advance(Duration::from_secs(1));
    finish(&h).await;
    assert_eq!(f.target_queries(), first, "a cached poll finds none");
    for _ in 0..4 {
        h.advance(Duration::from_secs(5));
        finish(&h).await;
    }
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
}

/// A run above this one whose row or version cannot
/// be read withholds what this run shows people, rather than filtering without that run's
/// resources. A child run's step tells people something and ends with outputs after its parent
/// run's row (then its version) stopped reading: its outputs on the run view and what it told
/// people are withheld. Control: the same child under a parent that reads shows both.
#[tokio::test]
async fn a_run_above_that_cannot_be_read_withholds_what_its_child_shows() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    chatty(&f);
    let owner = f.owner_principal();
    for case in ["row", "version", "control"] {
        let child = f.save(&owner, &one_chatty()).await.unwrap();
        let parent = f.save(&owner, &handing(&child, "res_app")).await.unwrap();
        let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
        finish(&h).await;
        let child_run = child_of(&h, &run).await;
        let unread = match case {
            "row" => {
                "UPDATE p_flows.runs SET parent_run = 'wfr_01M7AAAAAAAAAAAAAAAAAAAAAA' WHERE id = $1"
            }
            "version" => {
                "UPDATE p_flows.runs SET version = version + 100 WHERE id = (SELECT parent_run FROM p_flows.runs WHERE id = $1)"
            }
            _ => "SELECT $1",
        };
        sqlx::query(unread)
            .bind(&child_run)
            .execute(h.pool())
            .await
            .unwrap();
        for _ in 0..5 {
            h.advance(Duration::from_secs(1));
            finish(&h).await;
        }
        let view = f.view(&child_run).await.unwrap();
        let outputs = &attempt(&view, "go", 1)["outputs"];
        let told: Vec<Value> = sqlx::query_scalar(
            "SELECT data FROM one_outbox WHERE event_type = 'notify.requested' AND data->>'request_key' = $1",
        )
        .bind(format!("{child_run}:go:1"))
        .fetch_all(h.pool())
        .await
        .unwrap();
        assert_eq!(told.len(), 3, "{case}: {told:?}");
        if case == "control" {
            assert_eq!(outputs["said"], "plain-word", "control: {view}");
            assert!(
                told.iter().all(|t| t["title"] == "plain-word"),
                "control: {told:?}"
            );
        } else {
            assert!(
                outputs.get("said").is_none()
                    && outputs["_withheld"]
                        .as_str()
                        .is_some_and(|w| w.contains("withheld")),
                "{case}: {view}"
            );
            assert!(
                told.iter()
                    .all(|t| t["title"].as_str().is_some_and(|w| w.contains("withheld"))),
                "{case}: {told:?}"
            );
        }
    }
}

/// `test.event`: a holdable event kind (`ScriptedTrigger`: fires when every filter field equals
/// the event's; its bucket is `data.bucket`, else the event; its subject is `data.subject`). It
/// declares `name`, `n` and `bucket`: nothing else of an event reaches a run.
const EVENT_FIELDS: &[Output] = &[
    Output {
        name: "name",
        kind: ValueKind::String,
        description: "",
    },
    Output {
        name: "n",
        kind: ValueKind::Number,
        description: "",
    },
    Output {
        name: "bucket",
        kind: ValueKind::String,
        description: "",
    },
];

/// Registers `test.event`.
fn test_event(f: &Fixture) {
    let spec = TriggerKindSpec {
        fields: EVENT_FIELDS,
        source: TriggerSource::Event {
            types: &["test.event"],
        },
        holdable: true,
        ..TriggerKindSpec::new("test.event", "test", "A test event")
    };
    assert!(
        f.triggers()
            .register(spec, Some(Arc::new(ScriptedTrigger::new())))
            .taken()
    );
}

/// How far the database's clock runs ahead of this host's, in nanoseconds (behind when negative),
/// as `setup` last read it: every test reads the same database.
static DATABASE_AHEAD_NS: AtomicI64 = AtomicI64::new(0);

/// A committed `test.event` of the fixture's workspace, stamped now by the database's clock:
/// a committed event's time is the database's (its outbox row's `created_at`), which in another
/// container may be minutes off this host's (Docker Desktop's, after a sleep), and a trigger takes
/// only the events committed once it listened. `committed` reads the database's clock itself.
fn event(f: &Fixture, data: Value) -> Event {
    Event::new(
        ulid::Ulid::new(),
        1,
        format!("test:{}", f.workspace),
        "test.event",
        time::OffsetDateTime::now_utc()
            + time::Duration::nanoseconds(DATABASE_AHEAD_NS.load(Ordering::Relaxed)),
        data,
    )
}

/// A workflow `trigger` starts: one backup of a literal resource.
fn evented(trigger: Value) -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "On an event",
        "triggers": [trigger],
        "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
    })
}

/// A run as `fired` lists it: the event's `n`, the status and the reason.
type Seen = (Option<i64>, String, Option<String>);

/// The runs of `workflow`, oldest first.
async fn fired(f: &Fixture, workflow: &str) -> Vec<Seen> {
    let list = f.list(workflow).await.unwrap();
    list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .map(|r| {
            (
                r["trigger"]["fields"]["n"].as_i64(),
                r["status"].as_str().unwrap().to_owned(),
                r["reason"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

fn ran(n: i64) -> Seen {
    (Some(n), "succeeded".into(), None)
}

fn not_run(n: i64, status: &str, reason: &str) -> Seen {
    (Some(n), status.into(), Some(reason.into()))
}

/// A-H61-5: ten events of one bucket within a trigger's 30 s debounce start one run
/// when the window that opened with the first ends (a steady stream still fires), with the newest
/// event's declared fields only; an event the filter does not match starts nothing. Every event
/// delivered again (the consumer delivers at least once), after its bucket fired, changes nothing.
/// Control: a new event of the bucket opens a new window and starts one more run.
#[tokio::test]
async fn events_in_a_debounce_window_start_one_run_and_none_starts_twice() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    assert!(f.wants("test.event") && !f.wants("test.other"));
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(
                json!({ "kind": "test.event", "filter": { "name": "pushed" }, "debounce": "30s" }),
            ),
        )
        .await
        .unwrap();
    let mut sent = Vec::new();
    for n in 0..10 {
        let one = event(
            &f,
            json!({ "name": "pushed", "bucket": "main", "n": n, "token": "not-declared" }),
        );
        f.deliver(&one).await.unwrap();
        sent.push(one);
        h.advance(Duration::from_secs(2));
        finish(&h).await;
    }
    f.deliver(&event(
        &f,
        json!({ "name": "other", "bucket": "main", "n": 99 }),
    ))
    .await
    .unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [], "nothing before the window ends");
    // 20 s after the first event; the window ends at 30 s.
    h.advance(Duration::from_secs(11));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(9)]);
    let list = f.list(&wf).await.unwrap();
    assert_eq!(
        list["runs"][0]["trigger"],
        json!({ "kind": "test.event", "fields": { "name": "pushed", "bucket": "main", "n": 9 } }),
        "only the declared fields of the newest event"
    );
    assert_eq!(kinds.backup.total(), 1);
    // Delivered again, after the bucket fired: nothing changes.
    for one in &sent {
        f.deliver(one).await.unwrap();
    }
    h.advance(Duration::from_secs(60));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(9)], "no event starts twice");
    assert_eq!(kinds.backup.total(), 1);
    // Control: a new event of the bucket opens a new window.
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "bucket": "main", "n": 10 }),
    ))
    .await
    .unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(9), ran(10)]);
}

/// Plan §7.1 step 3: an event is remembered per trigger for a week; one delivered again
/// after that (a consumer that was down) still finds the run it started, by the run's key, and
/// starts nothing. Control: a new event starts its run.
#[tokio::test]
async fn an_event_delivered_again_after_a_week_finds_its_run() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    let first = event(&f, json!({ "name": "pushed", "n": 1 }));
    f.deliver(&first).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    h.advance(Duration::from_hours(24 * 8));
    finish(&h).await;
    // The next event forgets the deliveries older than a week.
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 2 })))
        .await
        .unwrap();
    finish(&h).await;
    f.deliver(&first).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1), ran(2)],
        "no event starts twice"
    );
    assert_eq!(kinds.backup.total(), 2);
}

/// A run keyed by its trigger's place (`evt:<event>:<place>`, as the runs
/// started before the deploy of `trigger_identity`, or by an older server during it, are) still
/// holds its event: delivered again once its delivery was forgotten (a week on), it starts
/// nothing. Were its run looked for by identity only, the event would run a second time.
/// Control: a run keyed by identity holds its event a week on though a save moved its trigger past
/// another (its key alone: its delivery was forgotten too), and a new event starts its run.
#[tokio::test]
async fn an_event_delivered_again_after_a_week_finds_its_run_keyed_by_place_or_by_identity() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let with = |triggers: Value| {
        json!({
            "schema": "ever-flow/v1", "name": "On an event",
            "triggers": triggers,
            "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
        })
    };
    let pushed = json!({ "kind": "test.event", "filter": { "name": "pushed" } });
    let other = json!({ "kind": "test.event", "filter": { "name": "other" } });
    let wf = f.save(&owner, &with(json!([pushed]))).await.unwrap();
    let first = event(&f, json!({ "name": "pushed", "n": 1 }));
    f.deliver(&first).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    // Keyed as a run started before the deploy, or by an older server during it: by place.
    sqlx::query("UPDATE p_flows.runs SET dedupe_key = 'evt:' || $2 || ':0' WHERE workflow_id = $1")
        .bind(&wf)
        .bind(first.id.to_string())
        .execute(h.pool())
        .await
        .unwrap();
    h.advance(Duration::from_hours(24 * 8));
    finish(&h).await;
    // The next event forgets the deliveries older than a week.
    let second = event(&f, json!({ "name": "pushed", "n": 2 }));
    f.deliver(&second).await.unwrap();
    finish(&h).await;
    f.deliver(&first).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1), ran(2)],
        "keyed by place: no event starts twice"
    );
    // Control: keyed by identity, its trigger moved past another.
    f.save_version(&owner, &wf, &with(json!([other, pushed])))
        .await
        .unwrap();
    h.advance(Duration::from_hours(24 * 8));
    finish(&h).await;
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 3 })))
        .await
        .unwrap();
    finish(&h).await;
    f.deliver(&second).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1), ran(2), ran(3)],
        "control: keyed by identity"
    );
    assert_eq!(kinds.backup.total(), 3);
}

/// A `test.event` committed now by the database's clock, as an outbox row's `created_at` is.
async fn committed(h: &ProgramHarness, f: &Fixture, data: Value) -> Event {
    let at: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(h.pool())
        .await
        .unwrap();
    Event {
        ts: at,
        ..event(f, data)
    }
}

/// A trigger takes only the events committed once
/// it listened. An event committed before its workflow was saved, delivered late (a consumer whose
/// cursor is still behind it, or delivered again), starts nothing; nor does one committed before a
/// save changed the trigger's filter to match it, or one committed while the workflow was paused,
/// delivered once it is resumed. A save that keeps the trigger as it was keeps listening: an event
/// committed between the two saves starts its run. Control: an event committed after each starts
/// its run. An older workflow listens to the same events all along, so each is recorded and the
/// inbox's taking decides; one committed before any workflow listened is not even recorded.
#[tokio::test]
async fn an_event_committed_before_its_trigger_listens_starts_nothing() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let on = |name: &str| evented(json!({ "kind": "test.event", "filter": { "name": name } }));
    let unheard = committed(&h, &f, json!({ "name": "pushed", "n": 0 })).await;
    let older = f.save(&owner, &on("other")).await.unwrap();
    let before = committed(&h, &f, json!({ "name": "pushed", "n": 1 })).await;
    let wf = f.save(&owner, &on("pushed")).await.unwrap();
    f.record(&unheard).await.unwrap();
    assert_eq!(
        inbox_program(&h, f.workspace).await,
        None,
        "nothing listened when it was committed: not recorded"
    );
    f.deliver(&before).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [],
        "committed before the workflow was saved"
    );
    let after = committed(&h, &f, json!({ "name": "pushed", "n": 2 })).await;
    f.deliver(&after).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(2)]);
    // Saved again, renamed, its trigger as it was: it keeps listening.
    let between = committed(&h, &f, json!({ "name": "pushed", "n": 3 })).await;
    let mut renamed = on("pushed");
    renamed["name"] = json!("On an event, renamed");
    f.save_version(&owner, &wf, &renamed).await.unwrap();
    f.deliver(&between).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(2), ran(3)], "the trigger kept");
    // Its filter changed: an event committed before, which only the new filter matches, is
    // recorded, never run.
    let tagged = committed(&h, &f, json!({ "name": "tagged", "n": 4 })).await;
    f.save_version(&owner, &wf, &on("tagged")).await.unwrap();
    f.deliver(&tagged).await.unwrap();
    finish(&h).await;
    let changed = not_run(4, "skipped", "trigger_changed");
    assert_eq!(
        fired(&f, &wf).await,
        [ran(2), ran(3), changed.clone()],
        "committed before the trigger changed"
    );
    // Paused: an event committed meanwhile, delivered once it is resumed.
    f.act(&owner, "flows.pause", json!({ "workflow": wf }))
        .await
        .unwrap();
    let asleep = committed(&h, &f, json!({ "name": "tagged", "n": 5 })).await;
    f.act(&owner, "flows.resume", json!({ "workflow": wf }))
        .await
        .unwrap();
    f.deliver(&asleep).await.unwrap();
    finish(&h).await;
    let resumed = not_run(5, "skipped", "workflow_resumed");
    assert_eq!(
        fired(&f, &wf).await,
        [ran(2), ran(3), changed.clone(), resumed.clone()],
        "committed while it was paused"
    );
    // Control: one committed after the resume.
    let after_resume = committed(&h, &f, json!({ "name": "tagged", "n": 6 })).await;
    f.deliver(&after_resume).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(2), ran(3), changed, resumed, ran(6)]
    );
    assert_eq!(fired(&f, &older).await, []);
    assert_eq!(kinds.backup.total(), 3);
}

/// Since when the trigger `idx` of `workflow` has listened (`listening_since`).
async fn listening(h: &ProgramHarness, workflow: &str, idx: i32) -> Option<time::OffsetDateTime> {
    sqlx::query_scalar(
        "SELECT listening_since FROM p_flows.triggers WHERE workflow_id = $1 AND idx = $2",
    )
    .bind(workflow)
    .bind(idx)
    .fetch_one(h.pool())
    .await
    .unwrap()
}

/// An event recorded while its trigger listened is never dropped silently. One
/// waiting in the inbox when its workflow is saved again with the trigger as it was still starts
/// its run; one waiting when a save changes the trigger, or when the workflow is paused and
/// resumed (a "kick"), is recorded `skipped` with its fields (`trigger_changed`,
/// `workflow_resumed`), never run, and delivered again changes nothing. Control: an event
/// committed after them starts its run.
#[tokio::test]
async fn an_event_waiting_when_its_trigger_changes_is_recorded_skipped() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let on = |filter: Value| evented(json!({ "kind": "test.event", "filter": filter }));
    let wf = f
        .save(&owner, &on(json!({ "name": "pushed" })))
        .await
        .unwrap();
    let pushed = |n: i64| json!({ "name": "pushed", "bucket": "main", "n": n });
    // Waiting when the workflow is saved again, renamed, its trigger as it was.
    let kept = committed(&h, &f, pushed(1)).await;
    f.record(&kept).await.unwrap();
    let mut renamed = on(json!({ "name": "pushed" }));
    renamed["name"] = json!("On an event, renamed");
    f.save_version(&owner, &wf, &renamed).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)], "the trigger kept");
    // Waiting when a save changes the trigger's filter, to one that still matches it.
    let waiting = committed(&h, &f, pushed(2)).await;
    f.record(&waiting).await.unwrap();
    f.save_version(
        &owner,
        &wf,
        &on(json!({ "name": "pushed", "bucket": "main" })),
    )
    .await
    .unwrap();
    finish(&h).await;
    let changed = not_run(2, "skipped", "trigger_changed");
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1), changed.clone()],
        "the trigger changed"
    );
    // Waiting when the workflow is paused and resumed.
    let kicked = committed(&h, &f, pushed(3)).await;
    f.record(&kicked).await.unwrap();
    for action in ["flows.pause", "flows.resume"] {
        f.act(&owner, action, json!({ "workflow": wf }))
            .await
            .unwrap();
    }
    finish(&h).await;
    let resumed = not_run(3, "skipped", "workflow_resumed");
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1), changed.clone(), resumed.clone()],
        "the workflow resumed"
    );
    // Delivered again: nothing changes.
    for again in [&kept, &waiting, &kicked] {
        f.deliver(again).await.unwrap();
    }
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1), changed.clone(), resumed.clone()],
        "delivered again"
    );
    // Control: one committed after them.
    let after = committed(&h, &f, pushed(4)).await;
    f.deliver(&after).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1), changed, resumed, ran(4)]);
    assert_eq!(kinds.backup.total(), 2);
}

/// A trigger row from before
/// `listening_since` (NULL, as an older server still writes during a rolling deploy) listens since
/// its workflow was created, as the backfill would make it: an event committed before the
/// workflow existed starts nothing, and a save that keeps the
/// trigger keeps the row NULL, so an event waiting when the workflow is first saved again still
/// starts its run. The backfill (migration `trigger_listening_backfill`) gives such a row its
/// workflow's `created_at`, which changes nothing it takes: an event committed before the
/// workflow existed starts nothing, one committed after starts its run, and a save that keeps the
/// trigger keeps that time.
#[tokio::test]
async fn a_trigger_from_before_its_listening_time_listens_since_its_workflow_was_created() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let on = evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } }));
    let wf = f.save(&owner, &on).await.unwrap();
    let created: time::OffsetDateTime =
        sqlx::query_scalar("SELECT created_at FROM p_flows.workflows WHERE id = $1")
            .bind(&wf)
            .fetch_one(h.pool())
            .await
            .unwrap();
    sqlx::query("UPDATE p_flows.triggers SET listening_since = NULL WHERE workflow_id = $1")
        .bind(&wf)
        .execute(h.pool())
        .await
        .unwrap();
    let before_it = |n: i64| Event {
        ts: created - time::Duration::hours(1),
        ..event(&f, json!({ "name": "pushed", "n": n }))
    };
    // NULL: since the workflow was created, as the backfill would make it.
    f.deliver(&before_it(1)).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [],
        "a row from before the column listens since its workflow was created"
    );
    // Waiting when the workflow is first saved again, its trigger as it was.
    let waiting = committed(&h, &f, json!({ "name": "pushed", "n": 2 })).await;
    f.record(&waiting).await.unwrap();
    let mut renamed = on.clone();
    renamed["name"] = json!("On an event, renamed");
    f.save_version(&owner, &wf, &renamed).await.unwrap();
    assert_eq!(
        listening(&h, &wf, 0).await,
        None,
        "a save that keeps the trigger keeps it"
    );
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(2)],
        "the first save after the column"
    );
    // The backfill.
    let backfill = FlowsPlugin::new()
        .migrations()
        .and_then(|set| {
            set.migrations
                .iter()
                .find(|m| m.name == "trigger_listening_backfill")
        })
        .expect("the backfill migration");
    sqlx::raw_sql(backfill.sql).execute(h.pool()).await.unwrap();
    assert_eq!(
        listening(&h, &wf, 0).await,
        Some(created),
        "backfilled: its workflow's created_at"
    );
    f.deliver(&before_it(3)).await.unwrap();
    let after = committed(&h, &f, json!({ "name": "pushed", "n": 4 })).await;
    f.deliver(&after).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(2), ran(4)],
        "committed before the workflow existed: nothing"
    );
    f.save_version(&owner, &wf, &on).await.unwrap();
    assert_eq!(
        listening(&h, &wf, 0).await,
        Some(created),
        "a save that keeps the trigger keeps the time"
    );
    assert_eq!(kinds.backup.total(), 2);
}

/// An event a trigger takes late (committed before a save changed
/// the trigger's filter to match it) is recorded `skipped` (`trigger_changed`) even when one of
/// its fields is not of its declared type: it is never run, so its fields are never judged.
/// With the refusal's arm before the late one, it would be `refused` (`invalid_field`). Control:
/// the same event committed once the trigger listens is refused.
#[tokio::test]
async fn a_late_event_with_an_invalid_field_is_skipped_not_refused() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let on = |name: &str| evented(json!({ "kind": "test.event", "filter": { "name": name } }));
    let wf = f.save(&owner, &on("pushed")).await.unwrap();
    let late = committed(&h, &f, json!({ "name": "tagged", "n": "four" })).await;
    f.save_version(&owner, &wf, &on("tagged")).await.unwrap();
    f.deliver(&late).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [(
            None,
            "skipped".to_owned(),
            Some("trigger_changed".to_owned())
        )],
        "committed before the trigger changed"
    );
    // Control: committed once the trigger listens, it is refused.
    f.deliver(&event(&f, json!({ "name": "tagged", "n": "five" })))
        .await
        .unwrap();
    finish(&h).await;
    let seen = fired(&f, &wf).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    let (n, status, reason) = &seen[1];
    assert_eq!((n, status.as_str()), (&None, "refused"), "{seen:?}");
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.starts_with("invalid_field")),
        "{seen:?}"
    );
    assert_eq!(kinds.backup.total(), 0);
}

/// A trigger's kind and filter decide which events it matches; its hold,
/// its debounce and its place among the triggers decide only what a match does. A save that
/// changes only those keeps the trigger's time: an event committed before each such save,
/// delivered after, starts its run, and the trigger listens since it was first saved.
#[tokio::test]
async fn a_trigger_saved_with_another_hold_debounce_or_place_keeps_listening() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let with = |triggers: Value| {
        json!({
            "schema": "ever-flow/v1", "name": "On an event",
            "triggers": triggers,
            "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
        })
    };
    let pushed = json!({ "kind": "test.event", "filter": { "name": "pushed" } });
    let wf = f.save(&owner, &with(json!([pushed]))).await.unwrap();
    let since = listening(&h, &wf, 0).await;
    assert!(since.is_some());
    let mut held = pushed.clone();
    held["hold"] = json!("drop");
    let mut slower = held.clone();
    slower["debounce"] = json!("30s");
    let other = json!({ "kind": "test.event", "filter": { "name": "other" } });
    let mut seen = Vec::new();
    for (n, triggers, why) in [
        (1, json!([held]), "its hold changed"),
        (2, json!([slower]), "its debounce changed"),
        (3, json!([other, slower]), "its place changed"),
    ] {
        let before = committed(&h, &f, json!({ "name": "pushed", "n": n })).await;
        f.save_version(&owner, &wf, &with(triggers)).await.unwrap();
        f.deliver(&before).await.unwrap();
        h.advance(Duration::from_secs(31));
        finish(&h).await;
        seen.push(ran(n));
        assert_eq!(fired(&f, &wf).await, seen, "{why}");
    }
    assert_eq!(listening(&h, &wf, 1).await, since, "kept through each");
    assert_eq!(kinds.backup.total(), 3);
}

/// An
/// event a trigger ran, delivered again once a save moved that trigger to another place (another
/// put before it), as it was, starts nothing again: its delivery and its run's key are remembered
/// by its identity, not its place (by place, it would run a second time: two backups).
#[tokio::test]
async fn an_event_delivered_again_after_its_trigger_moved_runs_once() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let with = |triggers: Value| {
        json!({
            "schema": "ever-flow/v1", "name": "On an event",
            "triggers": triggers,
            "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
        })
    };
    let pushed = json!({ "kind": "test.event", "filter": { "name": "pushed" } });
    let other = json!({ "kind": "test.event", "filter": { "name": "other" } });
    let wf = f.save(&owner, &with(json!([pushed]))).await.unwrap();
    let once = committed(&h, &f, json!({ "name": "pushed", "n": 1 })).await;
    f.deliver(&once).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    f.save_version(&owner, &wf, &with(json!([other, pushed])))
        .await
        .unwrap();
    f.deliver(&once).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1)],
        "delivered again after its trigger moved"
    );
    assert_eq!(kinds.backup.total(), 1);
}

/// A trigger's identity is its kind and filter and its place among its workflow's
/// triggers of the same kind and filter. Two such triggers (twins) fire once each, as before; a
/// save that moves them past another trigger, or swaps two different triggers, keeps every
/// identity, so an event they ran, delivered again, starts nothing again. By place, the twin moved
/// to a new place would run it a third time.
#[tokio::test]
async fn twin_triggers_fire_once_each_and_a_move_or_a_swap_runs_nothing_again() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let with = |triggers: Value| {
        json!({
            "schema": "ever-flow/v1", "name": "On an event",
            "triggers": triggers,
            "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
        })
    };
    let pushed = json!({ "kind": "test.event", "filter": { "name": "pushed" } });
    let main = json!({ "kind": "test.event", "filter": { "bucket": "main" } });
    let wf = f
        .save(&owner, &with(json!([pushed, pushed])))
        .await
        .unwrap();
    let first = committed(&h, &f, json!({ "name": "pushed", "n": 1 })).await;
    f.deliver(&first).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1), ran(1)],
        "twins fire once each"
    );
    // The twins moved past another trigger.
    f.save_version(&owner, &wf, &with(json!([main, pushed, pushed])))
        .await
        .unwrap();
    f.deliver(&first).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1), ran(1)], "the twins moved");
    // An event all three match, then the first two swapped.
    let all = committed(
        &h,
        &f,
        json!({ "name": "pushed", "bucket": "main", "n": 2 }),
    )
    .await;
    f.deliver(&all).await.unwrap();
    finish(&h).await;
    let seen = [ran(1), ran(1), ran(2), ran(2), ran(2)];
    assert_eq!(fired(&f, &wf).await, seen, "three triggers match");
    f.save_version(&owner, &wf, &with(json!([pushed, main, pushed])))
        .await
        .unwrap();
    f.deliver(&all).await.unwrap();
    f.deliver(&first).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, seen, "two triggers swapped");
    assert_eq!(kinds.backup.total(), 5);
}

/// A trigger's hold and debounce are outside its identity, as they are outside what
/// keeps its listening time (one function decides both, `triggers::identities` over the key a
/// save keeps the time by): a save that changes only them, and moves the trigger, keeps both, so
/// an event it ran, delivered again, starts nothing again, where by place it would run again
/// once its new debounce passed. Control: an event committed after the save runs.
#[tokio::test]
async fn a_trigger_changed_outside_its_identity_runs_an_event_delivered_again_once() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let with = |triggers: Value| {
        json!({
            "schema": "ever-flow/v1", "name": "On an event",
            "triggers": triggers,
            "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
        })
    };
    let pushed = json!({ "kind": "test.event", "filter": { "name": "pushed" } });
    let other = json!({ "kind": "test.event", "filter": { "name": "other" } });
    let wf = f.save(&owner, &with(json!([pushed]))).await.unwrap();
    let since = listening(&h, &wf, 0).await;
    let once = committed(&h, &f, json!({ "name": "pushed", "n": 1 })).await;
    f.deliver(&once).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    let mut changed = pushed.clone();
    changed["hold"] = json!("drop");
    changed["debounce"] = json!("30s");
    f.save_version(&owner, &wf, &with(json!([other, changed])))
        .await
        .unwrap();
    assert_eq!(listening(&h, &wf, 1).await, since, "its time kept");
    f.deliver(&once).await.unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)], "delivered again");
    let after = committed(&h, &f, json!({ "name": "pushed", "n": 2 })).await;
    f.deliver(&after).await.unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1), ran(2)], "control");
    assert_eq!(kinds.backup.total(), 2);
}

/// The migration `trigger_identity` gives each delivery remembered by place the
/// identity of the trigger at that place, so an event delivered again just after the deploy, once
/// a save moved its trigger, starts nothing again (without the backfill
/// it would run a second time). Control: the row by place stays as it was.
#[tokio::test]
async fn a_delivery_remembered_by_place_is_kept_by_identity() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let with = |triggers: Value| {
        json!({
            "schema": "ever-flow/v1", "name": "On an event",
            "triggers": triggers,
            "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
        })
    };
    let pushed = json!({ "kind": "test.event", "filter": { "name": "pushed" } });
    let other = json!({ "kind": "test.event", "filter": { "name": "other" } });
    let wf = f.save(&owner, &with(json!([pushed]))).await.unwrap();
    let once = committed(&h, &f, json!({ "name": "pushed", "n": 1 })).await;
    f.deliver(&once).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    // As an older server remembered it: by place only, its run keyed by place.
    sqlx::query("DELETE FROM p_flows.trigger_deliveries WHERE workflow_id = $1")
        .bind(&wf)
        .execute(h.pool())
        .await
        .unwrap();
    for statement in [
        "INSERT INTO p_flows.deliveries (workflow_id, trigger_idx, event_id, at)
         VALUES ($1, 0, $2, now()) ON CONFLICT DO NOTHING",
        "UPDATE p_flows.runs SET dedupe_key = 'evt:' || $2 || ':0' WHERE workflow_id = $1",
    ] {
        sqlx::query(statement)
            .bind(&wf)
            .bind(once.id.to_string())
            .execute(h.pool())
            .await
            .unwrap();
    }
    let identity = FlowsPlugin::new()
        .migrations()
        .and_then(|set| set.migrations.iter().find(|m| m.name == "trigger_identity"))
        .expect("the migration trigger_identity");
    sqlx::raw_sql(identity.sql).execute(h.pool()).await.unwrap();
    let by_place: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_flows.deliveries WHERE workflow_id = $1 AND trigger_idx = 0",
    )
    .bind(&wf)
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(by_place, 1, "control: the row by place is kept");
    f.save_version(&owner, &wf, &with(json!([other, pushed])))
        .await
        .unwrap();
    f.deliver(&once).await.unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1)],
        "delivered again after the deploy"
    );
    assert_eq!(kinds.backup.total(), 1);
}

/// During a rolling deploy an older server may take again an event a
/// newer one fired (the inbox tries it again on an older process after the newer one stopped part
/// way). The newer server remembers each delivery by place too, as an older one does, for one
/// release, so the older server's `remember` (its insert by place) finds it and starts nothing.
/// Were it remembered by identity only, the older one's insert would go in, and the event would
/// run twice. Control: the row is at the trigger's place, not another trigger's.
#[tokio::test]
async fn an_older_server_finds_a_delivery_a_newer_one_made() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let other = json!({ "kind": "test.event", "filter": { "name": "other" } });
    let pushed = json!({ "kind": "test.event", "filter": { "name": "pushed" } });
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "On an event",
                "triggers": [other, pushed],
                "steps": { "save": { "kind": "backup", "on": { "resource": "res_app" } } }
            }),
        )
        .await
        .unwrap();
    let once = event(&f, json!({ "name": "pushed", "n": 1 }));
    f.deliver(&once).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    // An older server's `remember` as it takes the event again (develop's insert, by place).
    for (place, inserted, what) in [
        (1, 0, "the older server finds the newer one's delivery"),
        (0, 1, "control: none at the other trigger's place"),
    ] {
        let done = sqlx::query(
            "INSERT INTO p_flows.deliveries (workflow_id, trigger_idx, event_id, at)
             VALUES ($1, $2, $3, now()) ON CONFLICT DO NOTHING",
        )
        .bind(&wf)
        .bind(place)
        .bind(once.id.to_string())
        .execute(h.pool())
        .await
        .unwrap();
        assert_eq!(done.rows_affected(), inserted, "{what}");
    }
    assert_eq!(kinds.backup.total(), 1);
}

/// A test event takes the database's clock (an outbox row's `created_at`
/// is the database's `now()`), not this host's: Docker Desktop's clock may be minutes off the
/// host's after a sleep, more than any fixed margin.
#[tokio::test]
async fn a_test_event_takes_the_databases_clock() {
    let Some((h, f, _)) = setup().await else {
        return;
    };
    let stamped = event(&f, json!({})).ts;
    let db: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(h.pool())
        .await
        .unwrap();
    let apart = (db - stamped).abs();
    assert!(
        apart < time::Duration::seconds(1),
        "{apart} from the database's clock"
    );
}

/// A-H61-5 (plan §7.1 step 4): while a provider holds an event's subject, a trigger that
/// releases (the default) keeps the event and fires once when the hold ends; one that drops records
/// the run `skipped` (`held`). A hold with no known end is looked at again every 5 minutes until it
/// is released. Control: an event about a subject nobody holds starts both at once.
#[tokio::test]
async fn a_held_subject_fires_when_its_hold_ends_or_is_dropped() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let hold = Arc::new(ScriptedHold::named("window"));
    assert!(f.holds().register(hold.clone()));
    let owner = f.owner_principal();
    let released = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    let dropped = f
        .save(
            &owner,
            &evented(
                json!({ "kind": "test.event", "filter": { "name": "pushed" }, "hold": "drop" }),
            ),
        )
        .await
        .unwrap();
    let app = ScriptedHold::resource("res_app");
    let about = |id: &str, n: i64| json!({ "name": "pushed", "n": n, "subject": { "kind": "resource", "id": id } });
    hold.hold(
        app.clone(),
        Some(h.clock().now() + time::Duration::hours(1)),
    );
    f.deliver(&event(&f, about("res_app", 1))).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &released).await, [], "kept while held");
    assert_eq!(fired(&f, &dropped).await, [not_run(1, "skipped", "held")]);
    h.advance(Duration::from_mins(30));
    finish(&h).await;
    assert_eq!(fired(&f, &released).await, [], "still held");
    h.advance(Duration::from_mins(31));
    finish(&h).await;
    assert_eq!(
        fired(&f, &released).await,
        [ran(1)],
        "fired as the hold ended"
    );
    assert_eq!(kinds.backup.total(), 1);

    // A hold with no known end.
    hold.hold(app.clone(), None);
    f.deliver(&event(&f, about("res_app", 2))).await.unwrap();
    h.advance(Duration::from_mins(10));
    finish(&h).await;
    assert_eq!(fired(&f, &released).await, [ran(1)], "kept while held");
    hold.release(&app);
    h.advance(Duration::from_secs(5 * 60 + 1));
    finish(&h).await;
    assert_eq!(
        fired(&f, &released).await,
        [ran(1), ran(2)],
        "fired at the next look after the release"
    );
    assert_eq!(
        fired(&f, &dropped).await,
        [not_run(1, "skipped", "held"), not_run(2, "skipped", "held")]
    );

    // Control: a subject nobody holds.
    f.deliver(&event(&f, about("res_other", 3))).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &released).await, [ran(1), ran(2), ran(3)]);
    assert_eq!(
        fired(&f, &dropped).await,
        [
            not_run(1, "skipped", "held"),
            not_run(2, "skipped", "held"),
            ran(3)
        ]
    );
    assert_eq!(kinds.backup.total(), 4);
}

/// Plan §7.3: a burst of five events, each its own run, while the first runs: `queue` runs
/// all five in turn; `skip_while_running` runs the first and records the other four `skipped`
/// (`running`); `one_at_a_time` cancels each run still queued behind the running one
/// (`canceled`, `superseded`) as a newer one comes, so the first and the newest run.
#[tokio::test]
async fn a_burst_of_events_follows_the_workflows_concurrency() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let skipped = |n| not_run(n, "skipped", "running");
    let superseded = |n| not_run(n, "canceled", "superseded");
    for (rule, expected) in [
        ("queue", (0..5).map(ran).collect::<Vec<_>>()),
        (
            "skip_while_running",
            vec![ran(0), skipped(1), skipped(2), skipped(3), skipped(4)],
        ),
        (
            "one_at_a_time",
            vec![ran(0), superseded(1), superseded(2), superseded(3), ran(4)],
        ),
    ] {
        let mut doc = evented(json!({ "kind": "test.event", "filter": { "name": rule } }));
        doc["settings"] = json!({ "concurrency": rule });
        let wf = f.save(&owner, &doc).await.unwrap();
        kinds.backup.script(0, true, 1000);
        for n in 0..5 {
            f.deliver(&event(&f, json!({ "name": rule, "n": n })))
                .await
                .unwrap();
            finish(&h).await;
        }
        kinds.backup.script(0, true, 0);
        for _ in 0..10 {
            h.advance(Duration::from_secs(2));
            finish(&h).await;
        }
        assert_eq!(fired(&f, &wf).await, expected, "{rule}");
        if rule == "queue" {
            // In the order they ran, not only the order they were made.
            let list = f.list(&wf).await.unwrap();
            let n_of: BTreeMap<String, i64> = list["runs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    (
                        r["id"].as_str().unwrap().to_owned(),
                        r["trigger"]["fields"]["n"].as_i64().unwrap(),
                    )
                })
                .collect();
            let ran_in: Vec<i64> = kinds
                .backup
                .inputs()
                .iter()
                .filter_map(|(key, _)| key.split(':').next().and_then(|run| n_of.get(run)))
                .copied()
                .collect();
            assert_eq!(ran_in, [0, 1, 2, 3, 4], "queue runs them as they came");
        }
    }
}

/// Five workflows of one slow deploy each, each with a run acting (the workspace's limit).
async fn five_acting(h: &ProgramHarness, f: &Fixture, kinds: &Kinds) -> Vec<(String, String)> {
    let owner = f.owner_principal();
    kinds.deploy.script(0, true, 1000);
    let mut runs = Vec::new();
    for i in 0..5 {
        let mut doc = one_step("deploy");
        doc["name"] = json!(format!("Busy {i}"));
        let busy = f.save(&owner, &doc).await.unwrap();
        runs.push(
            f.run(&owner, &busy, &json!({ "app": "res_app" }))
                .await
                .unwrap(),
        );
    }
    finish(h).await;
    for (run, _) in &runs {
        let status: String = sqlx::query_scalar("SELECT status FROM p_flows.runs WHERE id = $1")
            .bind(run)
            .fetch_one(h.pool())
            .await
            .unwrap();
        assert_eq!(status, "running");
    }
    runs
}

/// Plan §7.3, D5: a workspace has at most `max_concurrent_runs` runs acting (5 unless the
/// settings say otherwise). Past it, a run a trigger starts is recorded `skipped`
/// (`workspace_limit`) and a run by hand is refused with 429 (`workspace_limit`, naming the
/// limit). Control: once the runs end, both start again. The five runs are of five workflows; five
/// runs of one workflow are one acting and four queued behind it, which no longer count
/// (`the_workspace_limit_counts_only_runs_that_act`).
#[tokio::test]
async fn past_the_workspace_limit_a_trigger_skips_and_a_start_by_hand_is_refused() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let busy = f.save(&owner, &one_step("deploy")).await.unwrap();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    five_acting(&h, &f, &kinds).await;
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [not_run(1, "skipped", "workspace_limit")]
    );
    let refused = f
        .run(&owner, &busy, &json!({ "app": "res_app" }))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, OneError::TooMany(_))
            && refused.to_string().contains("workspace_limit")
            && refused.to_string().contains("max_concurrent_runs"),
        "{refused}"
    );
    assert_eq!(kinds.backup.total(), 0);
    // Control: the five end, and both start again.
    kinds.deploy.script(0, true, 0);
    for _ in 0..10 {
        h.advance(Duration::from_secs(2));
        finish(&h).await;
    }
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 2 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [not_run(1, "skipped", "workspace_limit"), ran(2)]
    );
    f.run(&owner, &busy, &json!({ "app": "res_app" }))
        .await
        .unwrap();
}

/// `one_at_a_time` supersedes only runs started at the top (by hand, a
/// replay, a trigger), never a child run a parent's `run_workflow` step waits on: that child is its
/// parent's step and queues like `queue`. Started each of the three ways while a child waits
/// behind a run of the workflow, the child still runs and its parent succeeds. Control: a run
/// started at the top and queued behind the same run is superseded each time.
#[tokio::test]
async fn one_at_a_time_never_supersedes_a_child_run() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let leaf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "One at a time",
                "settings": { "concurrency": "one_at_a_time" },
                "triggers": [{ "kind": "test.event", "filter": { "name": "again" } }],
                "steps": { "deploy": { "kind": "deploy", "on": { "resource": "res_app" } } }
            }),
        )
        .await
        .unwrap();
    let parent = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Parent",
                "steps": { "child": { "kind": "run_workflow", "with": { "workflow": leaf } } }
            }),
        )
        .await
        .unwrap();
    // A finished run of the leaf, to replay.
    let (done, _) = f.run(&owner, &leaf, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&done).await.unwrap()["status"], "succeeded");
    for (n, how) in ["by hand", "a replay", "a trigger"].into_iter().enumerate() {
        kinds.deploy.script(0, true, 1000);
        let (ahead, _) = f.run(&owner, &leaf, &json!({})).await.unwrap();
        finish(&h).await;
        assert_eq!(f.view(&ahead).await.unwrap()["status"], "running", "{how}");
        // Control: a run started at the top, queued behind it.
        let (top, _) = f.run(&owner, &leaf, &json!({})).await.unwrap();
        let (waiting, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
        finish(&h).await;
        let child: String = sqlx::query_scalar("SELECT id FROM p_flows.runs WHERE parent_run = $1")
            .bind(&waiting)
            .fetch_one(h.pool())
            .await
            .unwrap();
        assert_eq!(f.view(&child).await.unwrap()["status"], "queued", "{how}");
        match how {
            "by hand" => {
                f.run(&owner, &leaf, &json!({})).await.unwrap();
            }
            "a replay" => {
                f.replay(&owner, &done, Some("deploy"), false)
                    .await
                    .unwrap();
            }
            _ => {
                f.deliver(&event(&f, json!({ "name": "again", "n": n })))
                    .await
                    .unwrap();
            }
        }
        finish(&h).await;
        let top = f.view(&top).await.unwrap();
        assert_eq!(
            (top["status"].as_str(), top["reason"].as_str()),
            (Some("canceled"), Some("superseded")),
            "control, {how}: {top}"
        );
        let view = f.view(&child).await.unwrap();
        assert_eq!(
            view["status"], "queued",
            "{how}: the child still waits: {view}"
        );
        kinds.deploy.script(0, true, 0);
        for _ in 0..10 {
            h.advance(Duration::from_secs(2));
            finish(&h).await;
        }
        assert_eq!(
            f.view(&child).await.unwrap()["status"],
            "succeeded",
            "{how}"
        );
        let view = f.view(&waiting).await.unwrap();
        assert_eq!(view["status"], "succeeded", "{how}: its parent: {view}");
    }
}

/// Ends `program` as the engine does when it gives up on it before its `fail` label could close
/// its run: the run's row stays as it was.
async fn end_unclosed(h: &ProgramHarness, program: &str) {
    sqlx::query(
        "UPDATE one_program SET status = 'failed', wait_reason = NULL, exclusive_group = NULL,
                last_error = 'the engine gave up', ended_at = now()
          WHERE id = $1",
    )
    .bind(program)
    .execute(h.pool())
    .await
    .unwrap();
}

/// The statuses of `runs` as their rows say, without reading them through a surface (which would
/// close a run whose program ended).
async fn rows(h: &ProgramHarness, runs: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (run, _) in runs {
        out.push(
            sqlx::query_scalar("SELECT status FROM p_flows.runs WHERE id = $1")
                .bind(run)
                .fetch_one(h.pool())
                .await
                .unwrap(),
        );
    }
    out
}

/// A run whose program ended without closing its row holds no slot
/// of the workspace's limit. When the count reaches the limit the start closes such runs (as `busy`
/// does) and counts again: a trigger's sixth event runs, and so does a start by hand, and the five
/// rows are closed `failed`, rather than holding their slots until someone lists runs.
#[tokio::test]
async fn a_run_whose_program_ended_unclosed_holds_no_slot() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    let stale = five_acting(&h, &f, &kinds).await;
    for (_, program) in &stale {
        end_unclosed(&h, program).await;
    }
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)], "a trigger");
    assert_eq!(rows(&h, &stale).await, ["failed"; 5], "closed as counted");
    // A start by hand, the same way.
    let stale = five_acting(&h, &f, &kinds).await;
    for (_, program) in &stale {
        end_unclosed(&h, program).await;
    }
    f.run(&owner, &wf, &json!({})).await.unwrap();
    assert_eq!(rows(&h, &stale).await, ["failed"; 5], "by hand");
}

/// Q-H61-6 (the default applied): the limit counts runs whose
/// program acts. Five runs parked on an approval and four runs queued behind a run of their own
/// workflow hold no slot: a trigger's event runs, and a start by hand starts. Five acting runs:
/// the event is recorded `skipped` (`workspace_limit`), and a start by hand and a replay answer 429
/// naming the limit.
#[tokio::test]
async fn the_workspace_limit_counts_only_runs_that_act() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    for i in 0..5 {
        let ask = f
            .save(
                &owner,
                &json!({
                    "schema": "ever-flow/v1", "name": format!("Ask {i}"),
                    "steps": { "ok": { "kind": "approve", "with": { "plan_text": "go" } } }
                }),
            )
            .await
            .unwrap();
        let (run, _) = f.run(&owner, &ask, &json!({})).await.unwrap();
        finish(&h).await;
        assert_eq!(f.view(&run).await.unwrap()["status"], "waiting");
    }
    kinds.deploy.script(0, true, 1000);
    let queue = f.save(&owner, &one_step("deploy")).await.unwrap();
    for _ in 0..5 {
        f.run(&owner, &queue, &json!({ "app": "res_app" }))
            .await
            .unwrap();
    }
    finish(&h).await;
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1)],
        "parked and queued runs hold no slot"
    );
    let (by_hand, _) = f.run(&owner, &wf, &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&by_hand).await.unwrap()["status"], "succeeded");

    // Five acting runs (the queue's front is one): the limit.
    for i in 0..4 {
        let mut doc = one_step("deploy");
        doc["name"] = json!(format!("Busy {i}"));
        let busy = f.save(&owner, &doc).await.unwrap();
        f.run(&owner, &busy, &json!({ "app": "res_app" }))
            .await
            .unwrap();
    }
    finish(&h).await;
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 2 })))
        .await
        .unwrap();
    finish(&h).await;
    let seen = fired(&f, &wf).await;
    assert_eq!(
        seen.last(),
        Some(&not_run(2, "skipped", "workspace_limit")),
        "{seen:?}"
    );
    let first = f.list(&wf).await.unwrap()["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["trigger"]["fields"]["n"] == 1)
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .unwrap();
    for (how, refused) in [
        ("by hand", f.run(&owner, &wf, &json!({})).await.unwrap_err()),
        (
            "a replay",
            f.replay(&owner, &first, Some("save"), false)
                .await
                .unwrap_err(),
        ),
    ] {
        assert!(
            matches!(refused, OneError::TooMany(_))
                && refused.to_string().contains("workspace_limit")
                && refused.to_string().contains("max_concurrent_runs"),
            "{how}: {refused}"
        );
    }
}

/// What bounds the runs the limit does not count. A workflow keeps
/// at most 20 runs queued behind the one acting: past it a trigger's start is recorded `skipped`
/// (`queue_full`) and a start by hand answers 429 (`queue_full`, naming the bound).
#[tokio::test]
async fn a_workflow_keeps_at_most_twenty_runs_waiting_their_turn() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    kinds.backup.script(0, true, 1000);
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 0 })))
        .await
        .unwrap();
    finish(&h).await;
    for n in 1..=20 {
        f.deliver(&event(&f, json!({ "name": "pushed", "n": n })))
            .await
            .unwrap();
    }
    finish(&h).await;
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 21 })))
        .await
        .unwrap();
    finish(&h).await;
    let seen = fired(&f, &wf).await;
    assert_eq!(seen.len(), 22, "{seen:?}");
    assert_eq!(seen[0].1, "running", "{seen:?}");
    assert!(
        seen[1..21].iter().all(|(_, s, _)| s == "queued"),
        "{seen:?}"
    );
    assert_eq!(seen[21], not_run(21, "skipped", "queue_full"), "{seen:?}");
    let refused = f.run(&owner, &wf, &json!({})).await.unwrap_err();
    assert!(
        matches!(refused, OneError::TooMany(_))
            && refused.to_string().contains("queue_full")
            && refused.to_string().contains("20"),
        "{refused}"
    );
}

/// The runs of the fixture's workspace that are running now.
async fn running(h: &ProgramHarness, f: &Fixture) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_flows.runs WHERE workspace_id = $1 AND status = 'running'",
    )
    .bind(f.workspace.to_string())
    .fetch_one(h.pool())
    .await
    .unwrap()
}

/// At the limit, a start whose workflow already has a run
/// acting only queues behind it, which never adds a run that acts: it queues (never `skipped`
/// `workspace_limit`, never 429) and runs once its front run has ended. Five workflows each have a
/// run acting; an event of the first, a start by hand of the second and a replay of the third all
/// queue, and while they run no more than five runs act at any moment. Were they counted, the
/// event would be recorded `skipped` (`workspace_limit`) and the other two would answer 429.
/// Control: an event of a sixth workflow is still recorded `skipped` (`workspace_limit`), and a
/// start by hand of it answers 429.
#[tokio::test]
async fn at_the_limit_a_start_that_only_queues_behind_its_own_workflow_queues() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let mut busy = Vec::new();
    for i in 0..5 {
        let doc = json!({
            "schema": "ever-flow/v1", "name": format!("Busy {i}"),
            "triggers": [{ "kind": "test.event", "filter": { "name": format!("busy{i}") } }],
            "steps": { "go": { "kind": "deploy", "on": { "resource": "res_app" } } }
        });
        busy.push(f.save(&owner, &doc).await.unwrap());
    }
    let sixth = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    // A finished run of the third, to replay.
    let (done, _) = f.run(&owner, &busy[2], &json!({})).await.unwrap();
    finish(&h).await;
    assert_eq!(f.view(&done).await.unwrap()["status"], "succeeded");
    kinds.deploy.script(0, true, 1000);
    for i in 0..5 {
        f.deliver(&event(&f, json!({ "name": format!("busy{i}"), "n": 0 })))
            .await
            .unwrap();
    }
    finish(&h).await;
    assert_eq!(running(&h, &f).await, 5, "the limit");

    f.deliver(&event(&f, json!({ "name": "busy0", "n": 1 })))
        .await
        .unwrap();
    let by_hand = f.run(&owner, &busy[1], &json!({})).await;
    let replayed = f.replay(&owner, &done, Some("go"), false).await;
    finish(&h).await;
    let seen = fired(&f, &busy[0]).await;
    assert_eq!(
        seen,
        [
            (Some(0), "running".to_owned(), None),
            (Some(1), "queued".to_owned(), None)
        ],
        "an event queues behind its workflow's run"
    );
    let (by_hand, _) = by_hand.expect("a start by hand queues behind its workflow's run");
    let replayed = replayed.expect("a replay queues behind its workflow's run");
    let replayed = replayed["run"].as_str().unwrap().to_owned();
    for run in [&by_hand, &replayed] {
        assert_eq!(f.view(run).await.unwrap()["status"], "queued");
    }
    assert_eq!(running(&h, &f).await, 5);

    // Control: a sixth workflow's start still meets the limit.
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &sixth).await,
        [not_run(1, "skipped", "workspace_limit")],
        "control"
    );
    let refused = f.run(&owner, &sixth, &json!({})).await.unwrap_err();
    assert!(
        matches!(refused, OneError::TooMany(_)) && refused.to_string().contains("workspace_limit"),
        "control: {refused}"
    );

    // The front runs end, the queued ones run after them: never more than five at once.
    kinds.deploy.script(0, true, 3);
    for _ in 0..30 {
        h.advance(Duration::from_secs(2));
        finish(&h).await;
        let now = running(&h, &f).await;
        assert!(now <= 5, "{now} runs acting");
    }
    assert_eq!(fired(&f, &busy[0]).await, [ran(0), ran(1)]);
    for run in [&by_hand, &replayed] {
        assert_eq!(f.view(run).await.unwrap()["status"], "succeeded");
    }
}

/// At the limit, a `skip_while_running` workflow with a run
/// going is held to its own rule first, since a start behind its running run would add no run
/// that acts: a start by hand answers 409 (`already_running`), not 429 (`workspace_limit`), and
/// its trigger records the event `skipped` (`running`), not `skipped` (`workspace_limit`). Five
/// workflows each have a run going, the first of them `skip_while_running`. Control: a sixth
/// workflow still meets the limit (`workspace_limit`, 429).
#[tokio::test]
async fn at_the_limit_a_skip_while_running_workflow_with_a_run_going_keeps_its_own_rule() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let mut busy = Vec::new();
    for i in 0..5 {
        let mut doc = json!({
            "schema": "ever-flow/v1", "name": format!("Busy {i}"),
            "triggers": [{ "kind": "test.event", "filter": { "name": format!("busy{i}") } }],
            "steps": { "go": { "kind": "deploy", "on": { "resource": "res_app" } } }
        });
        if i == 0 {
            doc["settings"] = json!({ "concurrency": "skip_while_running" });
        }
        busy.push(f.save(&owner, &doc).await.unwrap());
    }
    let sixth = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    kinds.deploy.script(0, true, 1000);
    for i in 0..5 {
        f.deliver(&event(&f, json!({ "name": format!("busy{i}"), "n": 0 })))
            .await
            .unwrap();
    }
    finish(&h).await;
    assert_eq!(running(&h, &f).await, 5, "the limit");

    let by_hand = f.run(&owner, &busy[0], &json!({})).await.unwrap_err();
    assert!(
        matches!(by_hand, OneError::Conflict(_)) && by_hand.to_string().contains("already_running"),
        "409 by hand: {by_hand}"
    );
    f.deliver(&event(&f, json!({ "name": "busy0", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &busy[0]).await,
        [
            (Some(0), "running".to_owned(), None),
            not_run(1, "skipped", "running")
        ],
        "its trigger"
    );

    // Control: a sixth workflow's start still meets the limit.
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &sixth).await,
        [not_run(1, "skipped", "workspace_limit")],
        "control"
    );
    let refused = f.run(&owner, &sixth, &json!({})).await.unwrap_err();
    assert!(
        matches!(refused, OneError::TooMany(_)) && refused.to_string().contains("workspace_limit"),
        "control: {refused}"
    );
}

/// A run left `waiting` after its program ended (the engine
/// gave up on it before its row was closed) does not hide the run that acts behind it. If any
/// `waiting` row kept its workflow out of the count, with that workflow's next run acting and four
/// others the workspace would start a sixth. A running run always counts; at the limit
/// the start looks at the front row of each workflow counted, the stale `waiting` one included,
/// closes it `failed` at the engine's time, and the event is recorded `skipped`
/// (`workspace_limit`).
#[tokio::test]
async fn a_stale_waiting_run_hides_no_run_that_acts() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    kinds.deploy.script(0, true, 1000);
    for i in 0..4 {
        let mut doc = one_step("deploy");
        doc["name"] = json!(format!("Busy {i}"));
        let busy = f.save(&owner, &doc).await.unwrap();
        f.run(&owner, &busy, &json!({ "app": "res_app" }))
            .await
            .unwrap();
    }
    // A fifth workflow: its first run waits on an approval, its next (of a later version) deploys.
    let ask = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Ask, then deploy",
                "steps": { "ok": { "kind": "approve", "with": { "plan_text": "go" } } }
            }),
        )
        .await
        .unwrap();
    let stale = f.run(&owner, &ask, &json!({})).await.unwrap();
    finish(&h).await;
    f.save_version(
        &owner,
        &ask,
        &json!({
            "schema": "ever-flow/v1", "name": "Ask, then deploy",
            "steps": { "go": { "kind": "deploy", "on": { "resource": "res_app" } } }
        }),
    )
    .await
    .unwrap();
    let next = f.run(&owner, &ask, &json!({})).await.unwrap();
    finish(&h).await;
    let both = [stale.clone(), next.clone()];
    assert_eq!(rows(&h, &both).await, ["waiting", "queued"]);
    // The engine gives up on the waiting run's program without closing its row; the worker
    // promotes the next program of the workflow's queue.
    end_unclosed(&h, &stale.1).await;
    h.worker("test").promote_free_queues().await.unwrap();
    finish(&h).await;
    assert_eq!(rows(&h, &both).await, ["waiting", "running"]);
    assert_eq!(running(&h, &f).await, 5, "five act");

    f.deliver(&event(&f, json!({ "name": "pushed", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [not_run(1, "skipped", "workspace_limit")],
        "the run behind the stale row counts"
    );
    assert_eq!(rows(&h, &both).await, ["failed", "running"]);
    let at: time::OffsetDateTime =
        sqlx::query_scalar("SELECT finished_at FROM p_flows.runs WHERE id = $1")
            .bind(&stale.0)
            .fetch_one(h.pool())
            .await
            .unwrap();
    assert_eq!(at, h.clock().now(), "closed at the engine's time");
}

/// Makes every insert of a bucket fail with `sqlstate` (a trigger of the test's own on the
/// harness's database), counting the tries in `test_tries`; `None` lifts it.
async fn fail_buckets(h: &ProgramHarness, sqlstate: Option<&str>) {
    let Some(code) = sqlstate else {
        sqlx::query("DROP TRIGGER IF EXISTS test_fail ON p_flows.buckets")
            .execute(h.pool())
            .await
            .unwrap();
        return;
    };
    sqlx::query("CREATE SEQUENCE IF NOT EXISTS public.test_tries")
        .execute(h.pool())
        .await
        .unwrap();
    sqlx::query(
        "CREATE OR REPLACE FUNCTION public.test_fail() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM nextval('public.test_tries');
           RAISE EXCEPTION 'injected' USING ERRCODE = TG_ARGV[0];
         END $$",
    )
    .execute(h.pool())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER test_fail BEFORE INSERT ON p_flows.buckets
           FOR EACH ROW EXECUTE FUNCTION public.test_fail('{code}')"
    )))
    .execute(h.pool())
    .await
    .unwrap();
}

/// How many bucket inserts `fail_buckets` failed.
async fn tries(h: &ProgramHarness) -> i64 {
    sqlx::query_scalar(
        "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM public.test_tries",
    )
    .fetch_one(h.pool())
    .await
    .unwrap()
}

/// An error that may clear (a deadlock, SQLSTATE
/// 40P01, on the bucket's insert) never refuses an event: the firing is tried once and the event
/// waits first in its workspace's inbox, tried again a second later (the wait doubles to 5
/// minutes). No run is recorded (never `trigger_failed`), and taken again once the error has
/// cleared, the event runs. It is never tried twice back to back and then
/// recorded `refused` (`trigger_failed`), which would lose the event.
#[tokio::test]
async fn a_transient_error_never_refuses_an_event() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(
                json!({ "kind": "test.event", "filter": { "name": "pushed" }, "debounce": "30s" }),
            ),
        )
        .await
        .unwrap();
    fail_buckets(&h, Some("40P01")).await;
    let pushed = event(&f, json!({ "name": "pushed", "n": 1, "bucket": "main" }));
    let delivered = f.deliver(&pushed).await;
    assert_eq!(
        fired(&f, &wf).await,
        [],
        "a transient error records no run ({delivered:?})"
    );
    assert!(
        matches!(&delivered, Err(e) if e.to_string().contains("40P01")),
        "the harness's take answers it: {delivered:?}"
    );
    assert_eq!(tries(&h).await, 1, "tried once");
    let (waiting, inbox_tries, next_at): (String, i32, Option<time::OffsetDateTime>) =
        sqlx::query_as(
            "SELECT event_id, tries, next_at FROM p_flows.inbox WHERE workspace_id = $1",
        )
        .bind(f.workspace.to_string())
        .fetch_one(h.pool())
        .await
        .unwrap();
    assert_eq!(
        (waiting, inbox_tries, next_at),
        (
            pushed.id.to_string(),
            1,
            Some(h.clock().now() + time::Duration::seconds(1))
        ),
        "it waits first in its workspace's inbox, a second"
    );
    fail_buckets(&h, None).await;
    f.deliver(&pushed).await.unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1)],
        "delivered again once the error cleared, it runs"
    );
    assert_eq!(kinds.backup.total(), 1);
}

/// An error that would come back on every try (a constraint
/// error, SQLSTATE 23514, on the bucket's insert) refuses the event at once, after one try: a run
/// recorded `refused` (`trigger_failed`) whose reason names the error's class, never what the
/// error or the event held, so the consumer moves on, not tried twice with
/// a reason that does not say why. Control: once the error is gone, the next event runs.
#[tokio::test]
async fn a_failure_that_would_repeat_refuses_the_event_at_once() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(
                json!({ "kind": "test.event", "filter": { "name": "pushed" }, "debounce": "30s" }),
            ),
        )
        .await
        .unwrap();
    fail_buckets(&h, Some("23514")).await;
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "n": 1, "bucket": "main" }),
    ))
    .await
    .unwrap();
    assert_eq!(tries(&h).await, 1, "tried once");
    let seen = fired(&f, &wf).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    let (n, status, reason) = &seen[0];
    assert_eq!((n, status.as_str()), (&None, "refused"), "{seen:?}");
    let reason = reason.as_deref().unwrap_or_default();
    assert!(
        reason.starts_with("trigger_failed")
            && reason.contains("a constraint error")
            && !reason.contains("injected"),
        "{reason}"
    );
    // Control.
    fail_buckets(&h, None).await;
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "n": 2, "bucket": "main" }),
    ))
    .await
    .unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await[1], ran(2), "control");
    assert_eq!(kinds.backup.total(), 1);
}

/// The place key holds on the path of a firing whose failure would repeat
/// (`failed`) too. An event whose run is keyed by its trigger's place (as runs started before the
/// deploy of `trigger_identity`, or by an older server during it, are), delivered again once its
/// delivery was forgotten (a week on), and whose firing now fails so, records nothing: its run
/// holds it. Without the place key on that path, a second run would be recorded beside it,
/// `refused` (`trigger_failed`). Control: a new event failing so is refused.
#[tokio::test]
async fn a_run_keyed_by_place_holds_its_event_when_its_firing_fails_for_good() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(
                json!({ "kind": "test.event", "filter": { "name": "pushed" }, "debounce": "30s" }),
            ),
        )
        .await
        .unwrap();
    let first = event(&f, json!({ "name": "pushed", "n": 1, "bucket": "main" }));
    f.deliver(&first).await.unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    // Keyed by place, as before the deploy, and its delivery forgotten, as a week on.
    for statement in [
        "UPDATE p_flows.runs SET dedupe_key = 'evt:' || $2 || ':0' WHERE workflow_id = $1",
        "DELETE FROM p_flows.trigger_deliveries WHERE workflow_id = $1 AND event_id = $2",
        "DELETE FROM p_flows.deliveries WHERE workflow_id = $1 AND event_id = $2",
    ] {
        sqlx::query(statement)
            .bind(&wf)
            .bind(first.id.to_string())
            .execute(h.pool())
            .await
            .unwrap();
    }
    fail_buckets(&h, Some("23514")).await;
    f.deliver(&first).await.unwrap();
    assert_eq!(tries(&h).await, 1, "its firing failed so");
    assert_eq!(
        fired(&f, &wf).await,
        [ran(1)],
        "keyed by place: nothing recorded beside its run"
    );
    // Control: a new event failing so is refused.
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "n": 2, "bucket": "main" }),
    ))
    .await
    .unwrap();
    assert_eq!(tries(&h).await, 2);
    let seen = fired(&f, &wf).await;
    assert_eq!(seen.len(), 2, "control: {seen:?}");
    assert!(
        seen[1].1 == "refused"
            && seen[1]
                .2
                .as_deref()
                .is_some_and(|reason| reason.starts_with("trigger_failed")),
        "control: {seen:?}"
    );
    fail_buckets(&h, None).await;
    assert_eq!(kinds.backup.total(), 1);
}

/// A debounce key is a name (a branch, a commit's id); one
/// over 1 KiB refuses its event at once with a reason of its own (`bucket_key_too_long`, naming its
/// length and the bound, never the key), before it reaches the bucket's index, whose rows hold at
/// most about 2.7 KB. Otherwise such an event would fail the index on every try and be refused
/// `trigger_failed`. Control: a key of exactly 1 KiB gathers and fires. Only where
/// the key would be gathered, with a debounce or under a hold that keeps the event: at debounce 0
/// with no hold the key is never indexed, and its event runs at once; under a hold it is refused
/// again.
#[tokio::test]
async fn a_debounce_key_over_a_kibibyte_is_refused_with_its_own_reason() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(
                json!({ "kind": "test.event", "filter": { "name": "pushed" }, "debounce": "30s" }),
            ),
        )
        .await
        .unwrap();
    // 10 400 characters that barely compress.
    let long: String = (0..400).map(|_| ulid::Ulid::new().to_string()).collect();
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "n": 1, "bucket": long }),
    ))
    .await
    .unwrap();
    let seen = fired(&f, &wf).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    let (n, status, reason) = &seen[0];
    assert_eq!((n, status.as_str()), (&None, "refused"), "{seen:?}");
    let reason = reason.as_deref().unwrap_or_default();
    assert!(
        reason.starts_with("bucket_key_too_long")
            && reason.contains("10400 bytes")
            && reason.contains("1024")
            && !reason.contains(&long[..26]),
        "{reason}"
    );
    // Control: a key at the bound.
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "n": 2, "bucket": "k".repeat(1024) }),
    ))
    .await
    .unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await[1], ran(2), "control");
    assert_eq!(kinds.backup.total(), 1);

    // Debounce 0 and no hold: never gathered, so it runs; held, it would be gathered.
    let hold = Arc::new(ScriptedHold::named("window"));
    assert!(f.holds().register(hold.clone()));
    hold.hold(ScriptedHold::resource("res_held"), None);
    let at_once = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "at-once" } })),
        )
        .await
        .unwrap();
    f.deliver(&event(
        &f,
        json!({ "name": "at-once", "n": 3, "bucket": long }),
    ))
    .await
    .unwrap();
    finish(&h).await;
    f.deliver(&event(
        &f,
        json!({ "name": "at-once", "n": 4, "bucket": long,
                "subject": { "kind": "resource", "id": "res_held" } }),
    ))
    .await
    .unwrap();
    finish(&h).await;
    let seen = fired(&f, &at_once).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0], ran(3), "at debounce 0 with no hold: {seen:?}");
    let (n, status, reason) = &seen[1];
    assert_eq!((n, status.as_str()), (&None, "refused"), "{seen:?}");
    assert!(
        reason
            .as_deref()
            .unwrap_or_default()
            .starts_with("bucket_key_too_long"),
        "held: {seen:?}"
    );
    assert_eq!(kinds.backup.total(), 2);
}

/// With no hold in force, an event joins the open or held bucket of its
/// key instead of starting a run of its own, so an older held event never fires after a newer
/// one: push A is held, the hold ends early, push B comes: one run, with B's fields (a bucket keeps
/// its last event's: the newest state of what the events are about). And a held bucket looks at
/// its hold at the earlier of the hold's end and the regular look (5 minutes), so a hold released
/// early is seen within the look.
#[tokio::test]
async fn an_older_held_event_never_fires_after_a_newer_one() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let hold = Arc::new(ScriptedHold::named("window"));
    assert!(f.holds().register(hold.clone()));
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    let app = ScriptedHold::resource("res_app");
    let push = |n: i64| {
        json!({ "name": "pushed", "n": n, "bucket": "main",
                "subject": { "kind": "resource", "id": "res_app" } })
    };
    hold.hold(
        app.clone(),
        Some(h.clock().now() + time::Duration::hours(1)),
    );
    f.deliver(&event(&f, push(1))).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [], "A is held");
    h.advance(Duration::from_mins(30));
    finish(&h).await;
    hold.release(&app);
    f.deliver(&event(&f, push(2))).await.unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(2)], "one run, with B's fields");
    h.advance(Duration::from_mins(40));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(2)], "A never fires after B");
    assert_eq!(kinds.backup.total(), 1);

    // A hold released early is seen within the look.
    hold.hold(
        app.clone(),
        Some(h.clock().now() + time::Duration::hours(1)),
    );
    f.deliver(&event(&f, push(3))).await.unwrap();
    finish(&h).await;
    h.advance(Duration::from_mins(10));
    finish(&h).await;
    hold.release(&app);
    h.advance(Duration::from_secs(5 * 60 + 1));
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [ran(2), ran(3)],
        "seen at the next look, not at the hold's end"
    );
}

/// The runs of `workflow` as (`n`, status, reason) with the run's id, oldest first.
async fn by_n(f: &Fixture, workflow: &str) -> Vec<(Option<i64>, String, Option<String>, String)> {
    let list = f.list(workflow).await.unwrap();
    list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .map(|r| {
            (
                r["trigger"]["fields"]["n"].as_i64(),
                r["status"].as_str().unwrap().to_owned(),
                r["reason"].as_str().map(str::to_owned),
                r["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// What a firing keeps is checked against the kind's declaration: a
/// field of another type than declared, or a field over 32 KiB (each field measured on its own, as
/// its JSON text), refuses the event (a run
/// recorded `refused`, `invalid_field`, naming the field and why, keeping no field), rather than a
/// run acting on what its kind never promised or without the field. Control: a well-formed event
/// runs.
#[tokio::test]
async fn a_field_of_the_wrong_type_or_too_large_refuses_the_event() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    f.deliver(&event(&f, json!({ "name": "pushed", "n": "nine" })))
        .await
        .unwrap();
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "n": 2, "bucket": "b".repeat(40 * 1024) }),
    ))
    .await
    .unwrap();
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 3 })))
        .await
        .unwrap();
    finish(&h).await;
    let seen = by_n(&f, &wf).await;
    assert_eq!(seen.len(), 3, "{seen:?}");
    for (i, why) in [(0, "`n` is not a number"), (1, "`bucket`")] {
        let (n, status, reason, _) = &seen[i];
        assert_eq!(*n, None, "no field is kept: {seen:?}");
        assert_eq!(status, "refused", "{seen:?}");
        let reason = reason.as_deref().unwrap_or_default();
        assert!(
            reason.starts_with("invalid_field") && reason.contains(why),
            "{reason}"
        );
    }
    assert_eq!(
        seen[1].2.as_deref().map(|r| r.contains("32768")),
        Some(true)
    );
    assert_eq!(
        (seen[2].0, seen[2].1.as_str()),
        (Some(3), "succeeded"),
        "control"
    );
}

/// A bucket its `flows.fire` program gives up on (held all its 31 days)
/// is recorded: a `skipped` run (`gave_up`) with the bucket's fields, never dropped silently.
#[tokio::test]
async fn a_bucket_its_program_gives_up_on_is_recorded() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let hold = Arc::new(ScriptedHold::named("window"));
    assert!(f.holds().register(hold.clone()));
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &evented(json!({ "kind": "test.event", "filter": { "name": "pushed" } })),
        )
        .await
        .unwrap();
    hold.hold(ScriptedHold::resource("res_app"), None);
    f.deliver(&event(
        &f,
        json!({ "name": "pushed", "n": 1, "subject": { "kind": "resource", "id": "res_app" } }),
    ))
    .await
    .unwrap();
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, []);
    h.advance(Duration::from_hours(24 * 32));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [not_run(1, "skipped", "gave_up")]);
}

/// A bucket fires only under the trigger it matched. Saved again with
/// another filter, or another kind, before the bucket fires, the bucket is dropped and recorded
/// `skipped` (`trigger_changed`), never fired under the new trigger. Control: saved again with the
/// trigger unchanged (only the name), the bucket fires.
#[tokio::test]
async fn a_bucket_fires_only_under_the_trigger_it_matched() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let on = |name: &str, title: &str| {
        let mut doc =
            evented(json!({ "kind": "test.event", "filter": { "name": name }, "debounce": "30s" }));
        doc["name"] = json!(title);
        doc
    };
    let wf = f.save(&owner, &on("pushed", "A")).await.unwrap();
    f.deliver(&event(&f, json!({ "name": "pushed", "n": 1 })))
        .await
        .unwrap();
    finish(&h).await;
    f.save_version(&owner, &wf, &on("merged", "A"))
        .await
        .unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [not_run(1, "skipped", "trigger_changed")],
        "another filter"
    );
    f.deliver(&event(&f, json!({ "name": "merged", "n": 2 })))
        .await
        .unwrap();
    finish(&h).await;
    let mut manual = on("merged", "A");
    manual["triggers"] = json!([{ "kind": "manual" }]);
    f.save_version(&owner, &wf, &manual).await.unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(
        fired(&f, &wf).await,
        [
            not_run(1, "skipped", "trigger_changed"),
            not_run(2, "skipped", "trigger_changed")
        ],
        "another kind"
    );
    assert_eq!(kinds.backup.total(), 0);
    // Control: the trigger unchanged.
    f.save_version(&owner, &wf, &on("merged", "A"))
        .await
        .unwrap();
    f.deliver(&event(&f, json!({ "name": "merged", "n": 3 })))
        .await
        .unwrap();
    finish(&h).await;
    f.save_version(&owner, &wf, &on("merged", "B"))
        .await
        .unwrap();
    h.advance(Duration::from_secs(31));
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await.last(), Some(&ran(3)), "control");
}

/// A run a trigger asked for that is recorded `skipped` or `refused`, and
/// a run `one_at_a_time` supersedes, get their audit row with the row and its event, as the
/// platform: `flows.run` naming the trigger (kind and `trigger_index`), the status and the reason;
/// `flows.cancel` naming the run whose start superseded it.
#[tokio::test]
async fn skipped_refused_and_superseded_runs_are_audited() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let with = |name: &str, settings: Value, inputs: Value| {
        let mut doc = evented(json!({ "kind": "test.event", "filter": { "name": name } }));
        doc["settings"] = settings;
        doc["inputs"] = inputs;
        doc
    };
    kinds.backup.script(0, true, 1000);
    let skips = f
        .save(
            &owner,
            &with(
                "skips",
                json!({ "concurrency": "skip_while_running" }),
                json!({}),
            ),
        )
        .await
        .unwrap();
    let needs_input = f
        .save(
            &owner,
            &with(
                "refuses",
                json!({}),
                json!({ "x": { "type": "string", "required": true } }),
            ),
        )
        .await
        .unwrap();
    let newest = f
        .save(
            &owner,
            &with(
                "newest",
                json!({ "concurrency": "one_at_a_time" }),
                json!({}),
            ),
        )
        .await
        .unwrap();
    for (name, n) in [
        ("skips", 1),
        ("skips", 2),
        ("refuses", 3),
        ("newest", 4),
        ("newest", 5),
        ("newest", 6),
    ] {
        f.deliver(&event(&f, json!({ "name": name, "n": n })))
            .await
            .unwrap();
        finish(&h).await;
    }
    let id_of = |runs: &[(Option<i64>, String, Option<String>, String)], n: i64| {
        runs.iter()
            .find(|r| r.0 == Some(n))
            .map(|r| r.3.clone())
            .unwrap()
    };
    let skipped = id_of(&by_n(&f, &skips).await, 2);
    let refused = id_of(&by_n(&f, &needs_input).await, 3);
    let newest_runs = by_n(&f, &newest).await;
    let (superseded, by) = (id_of(&newest_runs, 5), id_of(&newest_runs, 6));
    for (run, status) in [(&skipped, "skipped"), (&refused, "refused")] {
        let rows: Vec<(Value, Value)> = sqlx::query_as(
            "SELECT actor, data FROM one_audit WHERE action = 'flows.run' AND data->>'run' = $1",
        )
        .bind(run)
        .fetch_all(h.pool())
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "{status}: {rows:?}");
        let (actor, data) = &rows[0];
        assert_eq!(actor["kind"], "system", "{status}: {actor}");
        assert_eq!(data["status"], status, "{data}");
        assert_eq!(
            (&data["trigger"], &data["trigger_index"]),
            (&json!("test.event"), &json!(0)),
            "{data}"
        );
        assert!(data["reason"].is_string(), "{data}");
    }
    let rows: Vec<(Value, Value)> = sqlx::query_as(
        "SELECT actor, data FROM one_audit WHERE action = 'flows.cancel' AND target = $1",
    )
    .bind(&superseded)
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0["kind"], "system");
    assert_eq!(
        rows[0].1,
        json!({ "reason": "superseded", "by": by }),
        "superseded by the newest start"
    );
}

// The schedule trigger and the job `flows.schedule_due` ---------------------------------

/// A workflow the schedule `cron` starts in `zone` (UTC when none): one backup of a literal
/// resource.
fn scheduled(cron: &str, zone: Option<&str>) -> Value {
    let mut filter = json!({ "cron": cron });
    if let Some(zone) = zone {
        filter["timezone"] = json!(zone);
    }
    let mut doc = evented(json!({ "kind": "schedule", "filter": filter }));
    doc["name"] = json!(format!("{cron} in {}", zone.unwrap_or("UTC")));
    doc
}

/// The instant `text` (RFC 3339).
fn instant(text: &str) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).unwrap()
}

/// `at` in RFC 3339 UTC, as a run's `scheduled_at` holds it.
fn rfc(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

/// Sets the engine's clock to `at`, forward or back.
fn set_clock(h: &ProgramHarness, at: time::OffsetDateTime) {
    let now = h.clock().now();
    h.clock().advance(at - now);
}

/// A run a schedule started: the time it was due, how many earlier times it counts as missed,
/// its status.
type Scheduled = (String, i64, String);

/// The runs of `workflow`, oldest first.
async fn scheduled_runs(f: &Fixture, workflow: &str) -> Vec<Scheduled> {
    let list = f.list(workflow).await.unwrap();
    list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .map(|r| {
            let fields = &r["trigger"]["fields"];
            (
                fields["scheduled_at"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                fields["missed"].as_i64().unwrap_or(-1),
                r["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn on_time(at: &str, missed: i64) -> Scheduled {
    (at.to_owned(), missed, "succeeded".to_owned())
}

/// Every 15 minutes from `first` to `last`, in RFC 3339 UTC.
fn every_quarter(first: &str, last: &str) -> Vec<String> {
    let (mut at, last) = (instant(first), instant(last));
    let mut out = Vec::new();
    while at <= last {
        out.push(rfc(at));
        at += time::Duration::minutes(15);
    }
    out
}

/// What the schedule grammar or the time-zone database does not have is refused at save,
/// naming the field and the part (`trigger.filter` at `/triggers/0/filter/cron` or
/// `…/timezone`), never saved to be ignored. Control: schedules it reads save, with a zone and
/// without one.
#[tokio::test]
async fn a_schedule_the_grammar_does_not_have_is_refused_at_save_naming_the_part() {
    let Some((_h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let cron = "/triggers/0/filter/cron";
    for (expression, zone, path, says) in [
        ("0 0 L * *", None, cron, "day of month: `L`"),
        ("0 0 * * 5#3", None, cron, "day of week: `5#3`"),
        ("5/15 * * * *", None, cron, "minute: `5/15`"),
        ("0 0 0 * * *", None, cron, "schedule: `0 0 0 * * *`"),
        (
            "30 2 * * *",
            Some("Mars/Olympus_Mons"),
            "/triggers/0/filter/timezone",
            "timezone: `Mars/Olympus_Mons`",
        ),
    ] {
        let refused = f
            .save(&owner, &scheduled(expression, zone))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("trigger.filter") && refused.contains(path) && refused.contains(says),
            "{expression} {zone:?}: {refused}"
        );
    }
    for (expression, zone) in [
        ("30 2 * * *", None),
        ("*/15 * * * *", Some("Europe/Berlin")),
        ("@daily", Some("Australia/Lord_Howe")),
    ] {
        f.save(&owner, &scheduled(expression, zone)).await.unwrap();
    }
}

/// Each time a schedule names runs once across two server processes running the job at
/// the same instants. The due row is claimed in the database (`FOR UPDATE SKIP LOCKED`): the
/// other process passes over it, or finds it no longer due once the claim commits, so it never
/// even reaches the run's key (`cron:<trigger>:<time>`, the second guard). Twenty times, every
/// 15 minutes.
#[tokio::test]
async fn each_time_a_schedule_names_runs_once_across_two_processes() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let other = f.second_process();
    let owner = f.owner_principal();
    let start = h.clock().now();
    let wf = f
        .save(&owner, &scheduled("*/15 * * * *", None))
        .await
        .unwrap();
    let mut seen = Vec::new();
    for _ in 0..20 {
        h.advance(Duration::from_mins(15));
        let (one, two) = tokio::join!(f.schedule_due(), other.schedule_due());
        let mut both = one.unwrap();
        both.extend(two.unwrap());
        seen.push(both);
        finish(&h).await;
    }
    assert!(seen.iter().all(|both| both == &["run"]), "{seen:?}");
    let want: Vec<Scheduled> = (1..=20)
        .map(|i| on_time(&rfc(start + time::Duration::minutes(15 * i)), 0))
        .collect();
    assert_eq!(scheduled_runs(&f, &wf).await, want);
}

/// Missed times are counted, not run. After downtime one run starts, for the latest time
/// due (the catch-up is bounded to one run); the earlier times since the last run are counted in
/// its `missed` field, at most 1000; the next time is the first after now, and a pass after it
/// starts nothing. Control: on time, `missed` is 0.
#[tokio::test]
async fn after_downtime_one_run_starts_for_the_latest_time_and_the_missed_are_counted() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    set_clock(&h, instant("2026-11-09T00:00:00Z"));
    let wf = f
        .save(&owner, &scheduled("*/15 * * * *", None))
        .await
        .unwrap();
    h.advance(Duration::from_mins(15));
    assert_eq!(f.schedule_due().await.unwrap(), ["run"]);
    finish(&h).await;
    // Down for 52 minutes: 00:30, 00:45 and 01:00 were due; it is 01:07.
    h.advance(Duration::from_mins(52));
    assert_eq!(f.schedule_due().await.unwrap(), ["run"]);
    finish(&h).await;
    assert_eq!(
        f.next_fire(&wf).await.unwrap(),
        Some(instant("2026-11-09T01:15:00Z"))
    );
    // Down for eleven days: 1,054 times were due before the latest; 1,000 are counted.
    h.advance(Duration::from_hours(24 * 11));
    assert_eq!(f.schedule_due().await.unwrap(), ["run"]);
    finish(&h).await;
    assert_eq!(f.schedule_due().await.unwrap(), Vec::<&str>::new());
    assert_eq!(
        f.next_fire(&wf).await.unwrap(),
        Some(instant("2026-11-20T01:15:00Z"))
    );
    assert_eq!(
        scheduled_runs(&f, &wf).await,
        [
            on_time("2026-11-09T00:15:00Z", 0),
            on_time("2026-11-09T01:00:00Z", 2),
            on_time("2026-11-20T01:00:00Z", 1000),
        ]
    );
}

/// A clock set back runs no time twice. After 00:15 ran, the clock goes back an hour: nothing
/// is due until it passes the next time (00:30) again, and a save that leaves the schedule as it
/// was keeps that next time. Set back again and saved with another schedule that names 00:15 too
/// (every 5 minutes), 00:15 finds its run by the key (`cron:0:<time>`) when it comes round:
/// `duplicate`, no second run; 00:20 then runs.
#[tokio::test]
async fn a_clock_set_back_runs_no_time_twice() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    set_clock(&h, instant("2026-11-09T00:00:00Z"));
    let wf = f
        .save(&owner, &scheduled("*/15 * * * *", None))
        .await
        .unwrap();
    h.advance(Duration::from_mins(15));
    assert_eq!(f.schedule_due().await.unwrap(), ["run"]);
    finish(&h).await;
    set_clock(&h, instant("2026-11-08T23:15:00Z"));
    let none = Vec::<&str>::new();
    assert_eq!(f.schedule_due().await.unwrap(), none);
    let mut renamed = scheduled("*/15 * * * *", None);
    renamed["name"] = json!("Renamed");
    f.save_version(&owner, &wf, &renamed).await.unwrap();
    assert_eq!(
        f.next_fire(&wf).await.unwrap(),
        Some(instant("2026-11-09T00:30:00Z")),
        "a save that leaves the schedule as it was keeps its next time"
    );
    while h.clock().now() < instant("2026-11-09T00:25:00Z") {
        h.advance(Duration::from_mins(5));
        assert_eq!(f.schedule_due().await.unwrap(), none, "{}", h.clock().now());
    }
    set_clock(&h, instant("2026-11-08T23:15:00Z"));
    f.save_version(&owner, &wf, &scheduled("*/5 * * * *", None))
        .await
        .unwrap();
    set_clock(&h, instant("2026-11-09T00:15:00Z"));
    assert_eq!(f.schedule_due().await.unwrap(), ["duplicate"]);
    h.advance(Duration::from_mins(5));
    assert_eq!(f.schedule_due().await.unwrap(), ["run"]);
    finish(&h).await;
    assert_eq!(
        scheduled_runs(&f, &wf).await,
        [
            on_time("2026-11-09T00:15:00Z", 0),
            on_time("2026-11-09T00:20:00Z", 0)
        ]
    );
}

/// Saves `schedules` (an expression and a zone) at `from` and runs the job every 5 minutes up to
/// `to`; answers the times each one's runs were due, in order. `None` without a database.
async fn walk(from: &str, to: &str, schedules: &[(&str, &str)]) -> Option<Vec<Vec<String>>> {
    let (h, f, _kinds) = setup().await?;
    set_clock(&h, instant(from));
    let owner = f.owner_principal();
    let mut flows = Vec::new();
    for &(cron, zone) in schedules {
        flows.push(f.save(&owner, &scheduled(cron, Some(zone))).await.unwrap());
    }
    while h.clock().now() < instant(to) {
        h.advance(Duration::from_mins(5));
        f.schedule_due().await.unwrap();
        finish(&h).await;
    }
    let mut out = Vec::new();
    for wf in &flows {
        let runs = scheduled_runs(&f, wf).await;
        assert!(
            runs.iter()
                .all(|(_, missed, status)| *missed == 0 && status == "succeeded"),
            "{runs:?}"
        );
        out.push(runs.into_iter().map(|(at, ..)| at).collect());
    }
    Some(out)
}

/// North: through the job, each schedule runs at the times the schedule contract names, in
/// real zones on their changes of the clock in 2027 (each expected time checked against another
/// implementation of the time-zone database): a fixed time once a day, at the first instant after
/// a skip and on the first pass of a repeat; every 15 minutes by real time, 15 minutes apart
/// across both. New York, and a zone that stopped changing its clock (Sao Paulo, which skipped
/// midnight in early November until 2018).
#[tokio::test]
async fn the_job_fires_by_the_rule_in_northern_zones_on_their_changes_of_the_clock() {
    // New York skips 02:00-03:00 on 14 March (07:00 UTC).
    let Some(north_spring) = walk(
        "2027-03-14T04:00:00Z",
        "2027-03-14T09:00:00Z",
        &[
            ("30 2 * * *", "America/New_York"),
            ("30 1 * * *", "America/New_York"),
            ("*/15 * * * *", "America/New_York"),
        ],
    )
    .await
    else {
        return;
    };
    assert_eq!(
        north_spring,
        [
            vec!["2027-03-14T07:00:00Z".to_owned()], // 02:30: 03:00 EDT, the end of the skip
            vec!["2027-03-14T06:30:00Z".to_owned()], // 01:30 EST, untouched
            every_quarter("2027-03-14T04:15:00Z", "2027-03-14T09:00:00Z"),
        ]
    );
    // New York repeats 01:00-02:00 on 7 November (06:00 UTC); Sao Paulo no longer skips midnight.
    let north_autumn = walk(
        "2027-11-07T02:00:00Z",
        "2027-11-07T08:00:00Z",
        &[
            ("30 1 * * *", "America/New_York"),
            ("30 2 * * *", "America/New_York"),
            ("0 0 * * *", "America/Sao_Paulo"),
            ("*/15 * * * *", "America/New_York"),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        north_autumn,
        [
            vec!["2027-11-07T05:30:00Z".to_owned()], // 01:30 EDT; not 01:30 EST
            vec!["2027-11-07T07:30:00Z".to_owned()], // 02:30 EST, untouched
            vec!["2027-11-07T03:00:00Z".to_owned()], // 00:00 -03, as on any day
            every_quarter("2027-11-07T02:15:00Z", "2027-11-07T08:00:00Z"),
        ]
    );
}

/// South: as in the north, Sydney and a change of 30 minutes (Lord Howe Island), on their
/// changes of the clock in 2027.
#[tokio::test]
async fn the_job_fires_by_the_rule_in_southern_zones_on_their_changes_of_the_clock() {
    // Sydney repeats 02:00-03:00 on 4 April (16:00 UTC on the 3rd); Lord Howe Island repeats
    // 01:30-02:00 (15:00 UTC).
    let Some(south_autumn) = walk(
        "2027-04-03T13:00:00Z",
        "2027-04-03T18:00:00Z",
        &[
            ("30 2 * * *", "Australia/Sydney"),
            ("45 1 * * *", "Australia/Lord_Howe"),
            ("*/15 * * * *", "Australia/Lord_Howe"),
        ],
    )
    .await
    else {
        return;
    };
    assert_eq!(
        south_autumn,
        [
            vec!["2027-04-03T15:30:00Z".to_owned()], // 02:30 AEDT; not 02:30 AEST, an hour later
            vec!["2027-04-03T14:45:00Z".to_owned()], // 01:45 +11; not 01:45 +10:30
            every_quarter("2027-04-03T13:15:00Z", "2027-04-03T18:00:00Z"),
        ]
    );
    // Sydney skips 02:00-03:00 on 3 October (16:00 UTC on the 2nd); Lord Howe Island skips
    // 02:00-02:30 (15:30 UTC).
    let south_spring = walk(
        "2027-10-02T13:00:00Z",
        "2027-10-02T18:00:00Z",
        &[
            ("30 2 * * *", "Australia/Sydney"),
            ("15 2 * * *", "Australia/Lord_Howe"),
            ("*/15 * * * *", "Australia/Sydney"),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        south_spring,
        [
            vec!["2027-10-02T16:00:00Z".to_owned()], // 02:30: 03:00 AEDT, the end of the skip
            vec!["2027-10-02T15:30:00Z".to_owned()], // 02:15: 02:30 +11, the end of the skip
            every_quarter("2027-10-02T13:15:00Z", "2027-10-02T18:00:00Z"),
        ]
    );
}

/// A paused workflow's times pass. Paused with `flows.pause`, each time due is answered
/// `ignored` (`workflow_paused`: no run recorded) and its next time moves on; resumed with
/// `flows.resume`, it runs from its next time and never catches up the times it slept through.
/// Control: before the pause, it runs.
#[tokio::test]
async fn a_paused_workflows_times_pass_and_are_not_run_on_resume() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    set_clock(&h, instant("2026-11-09T00:00:00Z"));
    let wf = f
        .save(&owner, &scheduled("*/15 * * * *", None))
        .await
        .unwrap();
    h.advance(Duration::from_mins(15));
    let mut passes = vec![f.schedule_due().await.unwrap()];
    finish(&h).await;
    let paused = f
        .act(&owner, "flows.pause", json!({ "workflow": wf }))
        .await
        .unwrap();
    assert_eq!(paused["state"], "paused", "{paused}");
    // 00:30, 00:45 and 01:00 pass while it is paused.
    for _ in 0..3 {
        h.advance(Duration::from_mins(15));
        passes.push(f.schedule_due().await.unwrap());
    }
    let resumed = f
        .act(&owner, "flows.resume", json!({ "workflow": wf }))
        .await
        .unwrap();
    assert_eq!(resumed["state"], "active", "{resumed}");
    passes.push(f.schedule_due().await.unwrap());
    finish(&h).await;
    h.advance(Duration::from_mins(15));
    passes.push(f.schedule_due().await.unwrap());
    finish(&h).await;
    assert_eq!(
        scheduled_runs(&f, &wf).await,
        [
            on_time("2026-11-09T00:15:00Z", 0),
            on_time("2026-11-09T01:15:00Z", 0)
        ],
        "not run on resume ({passes:?})"
    );
    assert_eq!(
        passes,
        [
            vec!["run"],
            vec!["ignored"],
            vec!["ignored"],
            vec!["ignored"],
            vec![],
            vec!["run"]
        ]
    );
}

/// The budget of a pass a test counts the rows of: one whole pass, whatever the machine's load
/// (210 rows can take longer than the harness's ten minutes on a loaded machine, which would
/// stop the pass short).
const WHOLE_PASS: Duration = Duration::from_hours(1);

/// A workflow with `n` schedule triggers, each `cron` in UTC.
fn many_scheduled(cron: &str, n: usize) -> Value {
    let mut doc = scheduled(cron, None);
    doc["triggers"] = json!(vec![
        json!({ "kind": "schedule", "filter": { "cron": cron } });
        n
    ]);
    doc
}

/// One pass fires every schedule due, past the 200 a pass once took:
/// 21 workflows of ten schedules each, 210 rows due at once, are all fired by one pass (a run, or a
/// run recorded `skipped` past the workspace's limit), none counted `missed`, and the next pass
/// finds none due.
#[tokio::test]
async fn one_pass_fires_every_schedule_due_past_two_hundred() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    set_clock(&h, instant("2026-11-09T00:00:00Z"));
    let ten = many_scheduled("* * * * *", 10);
    for _ in 0..21 {
        f.save(&owner, &ten).await.unwrap();
    }
    h.advance(Duration::from_mins(1));
    let pass = f.schedule_due_within(WHOLE_PASS).await.unwrap();
    assert_eq!(pass.len(), 210, "{pass:?}");
    assert!(
        pass.iter().all(|r| matches!(*r, "run" | "skipped")),
        "{pass:?}"
    );
    assert_eq!(f.schedule_due().await.unwrap(), Vec::<&str>::new());
    let missed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_flows.runs
          WHERE workspace_id = $1 AND (trigger->'fields'->>'missed')::int > 0",
    )
    .bind(f.workspace.to_string())
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(missed, 0);
    finish(&h).await;
}

/// One workspace's schedules never hold another's back. A pass takes
/// at most 20 rows of a workspace while another workspace has a row due, then comes back for the
/// rest: workspace A has 30 rows due before workspace B's one, and B's fires 21st, not 31st.
#[tokio::test]
async fn one_workspaces_schedules_never_hold_anothers_back() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let other = Fixture::new(&h).await.unwrap();
    let backup = StepKindSpec {
        on: OnRule::Resource(&[]),
        permission: "test:run",
        ..StepKindSpec::new("backup", "test", "backup")
    };
    assert!(
        other
            .steps()
            .register(backup, Runner::Code(Recording::new(json!({}))))
            .taken()
    );
    set_clock(&h, instant("2026-11-09T00:00:00Z"));
    let ten = many_scheduled("* * * * *", 10);
    for _ in 0..3 {
        f.save(&f.owner_principal(), &ten).await.unwrap();
    }
    // Due at 00:02, after A's 30 (due at 00:01).
    other
        .save(&other.owner_principal(), &scheduled("*/2 * * * *", None))
        .await
        .unwrap();
    h.advance(Duration::from_mins(2));
    let order = f.schedule_due_workspaces(WHOLE_PASS).await.unwrap();
    assert_eq!(order.len(), 31, "{order:?}");
    let b = other.workspace.to_string();
    assert_eq!(order.iter().position(|w| *w == b), Some(20), "{order:?}");
    finish(&h).await;
}

/// A pass out of time leaves the rest to the next. With no time to
/// spend, a pass fires one row and stops: three rows due take three passes, then none is due.
#[tokio::test]
async fn a_pass_out_of_time_leaves_the_rest_to_the_next() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    set_clock(&h, instant("2026-11-09T00:00:00Z"));
    f.save(&f.owner_principal(), &many_scheduled("* * * * *", 3))
        .await
        .unwrap();
    h.advance(Duration::from_mins(1));
    for _ in 0..3 {
        assert_eq!(
            f.schedule_due_within(Duration::ZERO).await.unwrap(),
            ["run"]
        );
    }
    assert_eq!(
        f.schedule_due_within(Duration::ZERO).await.unwrap(),
        Vec::<&str>::new()
    );
    finish(&h).await;
}

// A webhook trigger's address and `flows.hooks.rotate` ---------------------------------

/// A workflow its webhook starts; a run may read the body's `ref`.
fn hooked() -> Value {
    let mut doc = evented(json!({ "kind": "webhook", "filter": { "fields": ["ref"] } }));
    doc["name"] = json!("On a call");
    doc
}

/// What a call sends besides its body: `X-Ever-Timestamp`, `X-Ever-Signature-256` and
/// `X-Ever-Delivery`.
type Headers = [Option<String>; 3];

/// What a caller signs: the timestamp, a dot, the delivery id and a dot when it sends one, the body.
fn signed_bytes(at: i64, delivery: Option<&str>, body: &[u8]) -> Vec<u8> {
    let mut message = at.to_string().into_bytes();
    message.push(b'.');
    if let Some(delivery) = delivery {
        message.extend_from_slice(delivery.as_bytes());
        message.push(b'.');
    }
    message.extend_from_slice(body);
    message
}

/// The headers of a call to a hook, signed with `secret` at `at` (Unix seconds), as a caller signs
/// it.
fn signed(secret: &str, at: i64, body: &[u8], delivery: Option<&str>) -> Headers {
    let mac =
        ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), &signed_bytes(at, delivery, body));
    [
        Some(at.to_string()),
        Some(format!("sha256={mac}")),
        delivery.map(str::to_owned),
    ]
}

/// One call to `hook` from `addr`: the status and the body it answers.
async fn call(f: &Fixture, hook: &str, addr: &str, headers: &Headers, body: &[u8]) -> (u16, Value) {
    let [timestamp, signature, delivery] = headers;
    f.call_hook(
        hook,
        addr,
        [
            timestamp.as_deref(),
            signature.as_deref(),
            delivery.as_deref(),
        ],
        body,
    )
    .await
    .unwrap()
}

/// The engine's time, in Unix seconds.
fn unix(h: &ProgramHarness) -> i64 {
    h.clock().now().unix_timestamp()
}

/// Saves [`hooked`] as the owner and reveals its hook's secret: `(workflow, hook, secret)`.
async fn hooked_workflow(f: &Fixture) -> (String, String, String) {
    let owner = f.owner_principal();
    let wf = f.save(&owner, &hooked()).await.unwrap();
    let hook = f.hooks(&wf).await.unwrap()[0].1.clone();
    let revealed = f.reveal(&owner, &wf, &hook).await.unwrap();
    let secret = revealed["secret"].as_str().unwrap().to_owned();
    (wf, hook, secret)
}

/// A run a call started: its id, the body it got, its delivery, its status.
type Called = (String, Value, String, String);

/// The runs of `workflow`, oldest first.
async fn called_runs(f: &Fixture, workflow: &str) -> Vec<Called> {
    let list = f.list(workflow).await.unwrap();
    list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .map(|r| {
            let fields = &r["trigger"]["fields"];
            (
                r["id"].as_str().unwrap().to_owned(),
                fields["body"].clone(),
                fields["delivery"].as_str().unwrap_or_default().to_owned(),
                r["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// A call whose proof does not hold answers 401 and starts nothing: signed with another
/// secret, its body or its time changed after signing, a timestamp over five minutes old or
/// ahead, no signature, no timestamp. An unknown hook answers 404. Seven failures from one address
/// block nothing. Control: a call signed with the hook's secret starts one run, which gets only
/// the body's listed key (`ref`; the other keys are dropped unread) and, sent without a delivery
/// id, the SHA-256 of what was signed as its `delivery`.
#[tokio::test]
async fn a_bad_signature_answers_401_and_starts_nothing() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (wf, hook, secret) = hooked_workflow(&f).await;
    let now = unix(&h);
    let body = br#"{"ref":"main","token":"not for the run"}"#.as_slice();
    let good = signed(&secret, now, body, None);
    let mut time_changed = good.clone();
    time_changed[0] = Some((now + 1).to_string());
    let unauthorized = (401, json!({ "error": "unauthorized" }));
    for (case, headers, sent) in [
        (
            "another secret",
            signed("wfs_not_it", now, body, None),
            body,
        ),
        (
            "the body changed",
            good.clone(),
            br#"{"ref":"other"}"#.as_slice(),
        ),
        ("the time changed", time_changed, body),
        (
            "over five minutes old",
            signed(&secret, now - 301, body, None),
            body,
        ),
        (
            "over five minutes ahead",
            signed(&secret, now + 301, body, None),
            body,
        ),
        ("no signature", [good[0].clone(), None, None], body),
        ("no timestamp", [None, good[1].clone(), None], body),
    ] {
        assert_eq!(
            call(&f, &hook, "198.51.100.7", &headers, sent).await,
            unauthorized,
            "{case}"
        );
    }
    assert_eq!(
        call(
            &f,
            "wfh_01J9W6ZZZZZZZZZZZZZZZZZZZZ",
            "198.51.100.8",
            &good,
            body
        )
        .await,
        (404, json!({ "error": "no such hook" }))
    );
    assert_eq!(
        called_runs(&f, &wf).await,
        Vec::<Called>::new(),
        "nothing started"
    );

    let (status, started) = call(&f, &hook, "198.51.100.7", &good, body).await;
    assert_eq!(status, 202, "{started}");
    assert_eq!(started["result"], "run", "{started}");
    finish(&h).await;
    let delivery = ever_one_crypto::sigv4::sha256_hex(&signed_bytes(now, None, body));
    assert_eq!(
        called_runs(&f, &wf).await,
        [(
            started["run"].as_str().unwrap().to_owned(),
            json!({ "ref": "main" }),
            delivery,
            "succeeded".to_owned()
        )]
    );
}

/// A hook's secret is never readable after the answer that showed it. Its creator reveals
/// it once; a second reveal is refused (`secret_revealed`), and another member who may write
/// workflows is not shown it; the stored row holds it sealed. `flows.hooks.rotate` answers the
/// address and where to fetch the new secret, never a secret. From then on the old secret fails
/// (401) and the new one starts a run; it is revealed once, to whoever rotated it, not to the
/// creator.
#[tokio::test]
async fn a_hooks_secret_is_never_readable_after_the_answer_that_showed_it() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let member = Fixture::person(f.member("member").await.unwrap());
    let (wf, hook, secret) = hooked_workflow(&f).await;
    assert!(secret.starts_with("wfs_"), "{secret}");
    let again = f.reveal(&owner, &wf, &hook).await.unwrap_err().to_string();
    assert!(again.contains("secret_revealed"), "{again}");
    let other = f.reveal(&member, &wf, &hook).await.unwrap_err();
    assert!(matches!(other, OneError::Forbidden(_)), "{other}");
    let sealed: String =
        sqlx::query_scalar("SELECT secret_sealed FROM p_flows.hooks WHERE id = $1")
            .bind(&hook)
            .fetch_one(h.pool())
            .await
            .unwrap();
    assert!(!sealed.contains(&secret), "stored sealed");

    let rotated = f.rotate(&member, &wf, &hook).await.unwrap();
    assert_eq!(
        rotated,
        json!({
            "id": hook,
            "workflow": wf,
            "address": format!("/v1/hooks/flows/{hook}"),
            "reveal": format!("/v1/flows/{wf}/hooks/{hook}/secret"),
        })
    );
    let body = br#"{"ref":"main"}"#.as_slice();
    let now = unix(&h);
    assert_eq!(
        call(
            &f,
            &hook,
            "198.51.100.7",
            &signed(&secret, now, body, None),
            body
        )
        .await
        .0,
        401,
        "the old secret fails"
    );
    let creator = f.reveal(&owner, &wf, &hook).await.unwrap_err();
    assert!(matches!(creator, OneError::Forbidden(_)), "{creator}");
    let new = f.reveal(&member, &wf, &hook).await.unwrap()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new, secret);
    let again = f.reveal(&member, &wf, &hook).await.unwrap_err().to_string();
    assert!(again.contains("secret_revealed"), "{again}");
    let (status, started) = call(
        &f,
        &hook,
        "198.51.100.7",
        &signed(&new, now, body, None),
        body,
    )
    .await;
    assert_eq!(
        (status, &started["result"]),
        (202, &json!("run")),
        "{started}"
    );
    let gone = f
        .rotate(&owner, &wf, "wfh_01J9W6ZZZZZZZZZZZZZZZZZZZZ")
        .await
        .unwrap_err();
    assert!(matches!(gone, OneError::NotFound(_)), "{gone}");
}

/// One run per delivery. The same `X-Ever-Delivery` sent again, signed anew, answers the run
/// it started (`duplicate`). Without one, the same signed request sent again does too, while the
/// same body signed a second later is another call. A body that is not a JSON object, a listed key
/// that is not a string of at most 1 KiB, and a delivery id with a space answer 400 and start
/// nothing. An empty body starts a run with an empty `trigger.body`.
#[tokio::test]
async fn a_delivery_runs_once_and_the_same_body_later_is_another_call() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (wf, hook, secret) = hooked_workflow(&f).await;
    let addr = "198.51.100.7";
    let now = unix(&h);
    let one = br#"{"ref":"one"}"#.as_slice();
    let (_, first) = call(
        &f,
        &hook,
        addr,
        &signed(&secret, now, one, Some("d-1")),
        one,
    )
    .await;
    assert_eq!(first["result"], "run", "{first}");
    let (_, resent) = call(
        &f,
        &hook,
        addr,
        &signed(&secret, now + 9, one, Some("d-1")),
        one,
    )
    .await;
    assert_eq!(
        (&resent["result"], &resent["run"]),
        (&json!("duplicate"), &first["run"]),
        "{resent}"
    );
    let two = br#"{"ref":"two"}"#.as_slice();
    let request = signed(&secret, now, two, None);
    let (_, second) = call(&f, &hook, addr, &request, two).await;
    assert_eq!(second["result"], "run", "{second}");
    let (_, again) = call(&f, &hook, addr, &request, two).await;
    assert_eq!(
        (&again["result"], &again["run"]),
        (&json!("duplicate"), &second["run"]),
        "{again}"
    );
    let (_, later) = call(&f, &hook, addr, &signed(&secret, now + 1, two, None), two).await;
    assert_eq!(later["result"], "run", "{later}");
    assert_ne!(later["run"], second["run"]);
    for (case, sent, delivery, says) in [
        (
            "an array",
            b"[]".as_slice(),
            None,
            "the body is a JSON object",
        ),
        (
            "not JSON",
            b"{".as_slice(),
            None,
            "the body is a JSON object",
        ),
        (
            "a listed key not a string",
            br#"{"ref":7}"#.as_slice(),
            None,
            "`ref` is a string of at most 1024 bytes",
        ),
        (
            "a delivery id with a space",
            one,
            Some("d 2"),
            "`X-Ever-Delivery` is 1 to 128",
        ),
    ] {
        let (status, answer) =
            call(&f, &hook, addr, &signed(&secret, now, sent, delivery), sent).await;
        assert_eq!(status, 400, "{case}: {answer}");
        assert!(
            answer["error"].as_str().unwrap().starts_with(says),
            "{case}: {answer}"
        );
    }
    let long = format!(r#"{{"ref":"{}"}}"#, "a".repeat(1025));
    let (status, _) = call(
        &f,
        &hook,
        addr,
        &signed(&secret, now, long.as_bytes(), None),
        long.as_bytes(),
    )
    .await;
    assert_eq!(status, 400, "a listed key over 1 KiB");
    let (_, empty) = call(&f, &hook, addr, &signed(&secret, now + 2, b"", None), b"").await;
    assert_eq!(empty["result"], "run", "{empty}");
    finish(&h).await;
    let got: Vec<(Value, String)> = called_runs(&f, &wf)
        .await
        .into_iter()
        .map(|(_, body, delivery, status)| {
            assert_eq!(status, "succeeded");
            (body, delivery)
        })
        .collect();
    let hash =
        |at: i64, body: &[u8]| ever_one_crypto::sigv4::sha256_hex(&signed_bytes(at, None, body));
    assert_eq!(
        got,
        [
            (json!({ "ref": "one" }), "d-1".to_owned()),
            (json!({ "ref": "two" }), hash(now, two)),
            (json!({ "ref": "two" }), hash(now + 1, two)),
            (json!({}), hash(now + 2, b"")),
        ]
    );
}

/// At most 60 calls a minute per hook whose proof holds and whose body reads: the 61st answers
/// 429 and starts nothing, and a minute later calls are taken again. A call whose body or delivery
/// id does not read (400) starts nothing and is not counted. A call whose proof fails is not
/// counted for the hook (a stranger cannot use up its minute) but against its address on the hook:
/// the tenth within a minute blocks the address's failing calls to it for 15 minutes (429), while
/// a call from it whose proof holds still starts a run. Control: nine
/// failures, then a tenth more than a minute after the first, block nothing.
#[tokio::test]
async fn sixty_calls_a_minute_per_hook_and_an_address_that_keeps_failing_is_blocked() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let (wf, hook, secret) = hooked_workflow(&f).await;
    let body = br#"{"ref":"main"}"#.as_slice();
    let bad = |at: i64| signed("wfs_not_it", at, body, None);
    let (caller, stranger, flooder) = ("198.51.100.7", "203.0.113.9", "192.0.2.4");
    let good = |at: i64, n: usize| signed(&secret, at, body, Some(&format!("n-{n}")));
    let too_many = (429, json!({ "error": "too many calls" }));

    let now = unix(&h);
    for _ in 0..5 {
        assert_eq!(call(&f, &hook, stranger, &bad(now), body).await.0, 401);
    }
    // Calls whose body does not read are not counted.
    for _ in 0..70 {
        let array = b"[]".as_slice();
        let headers = signed(&secret, now, array, None);
        assert_eq!(call(&f, &hook, caller, &headers, array).await.0, 400);
    }
    // 59 calls the paused workflow ignores (they count), then the 60th.
    let paused = json!({ "workflow": wf });
    f.act(&owner, "flows.pause", paused.clone()).await.unwrap();
    for n in 1..=59 {
        let (status, ignored) = call(&f, &hook, caller, &good(now, n), body).await;
        assert_eq!((status, &ignored["result"]), (202, &json!("ignored")));
    }
    f.act(&owner, "flows.resume", paused).await.unwrap();
    assert_eq!(call(&f, &hook, caller, &good(now, 60), body).await.0, 202);
    assert_eq!(
        call(&f, &hook, caller, &good(now, 61), body).await,
        too_many,
        "the 61st within the minute"
    );
    h.advance(Duration::from_secs(61));
    let now = unix(&h);
    assert_eq!(call(&f, &hook, caller, &good(now, 62), body).await.0, 202);

    for _ in 0..9 {
        assert_eq!(call(&f, &hook, flooder, &bad(now), body).await.0, 401);
    }
    h.advance(Duration::from_secs(61));
    let now = unix(&h);
    assert_eq!(
        call(&f, &hook, flooder, &bad(now), body).await.0,
        401,
        "the tenth failure a minute after the first blocks nothing"
    );
    for _ in 0..9 {
        assert_eq!(call(&f, &hook, flooder, &bad(now), body).await.0, 401);
    }
    assert_eq!(
        call(&f, &hook, flooder, &bad(now), body).await,
        too_many,
        "blocked after ten failures within a minute"
    );
    assert_eq!(
        call(&f, &hook, flooder, &good(now, 63), body).await.0,
        202,
        "a call whose proof holds is never blocked"
    );
    assert_eq!(call(&f, &hook, caller, &good(now, 64), body).await.0, 202);
    h.advance(Duration::from_mins(15));
    let now = unix(&h);
    assert_eq!(
        call(&f, &hook, flooder, &bad(now), body).await.0,
        401,
        "the block ends after 15 minutes"
    );
    finish(&h).await;
    let deliveries: Vec<String> = called_runs(&f, &wf)
        .await
        .into_iter()
        .map(|(_, _, delivery, _)| delivery)
        .collect();
    assert_eq!(deliveries, ["n-60", "n-62", "n-63", "n-64"]);
}

/// Failed proofs block one address on one hook, and never a call
/// whose proof holds, since a hook's secret cannot be guessed: a sender behind an address others
/// share (a sending pool, a NAT) is never stopped by their failures. Ten failures within a minute
/// from one address against hook A: its next failing call to A answers 429, uncounted, while its
/// call to A signed with A's secret starts a run, and its calls to hook B (another workflow's;
/// another workspace's alike) are B's to count: failing, 401; signed, a run. Ten calls to an id no
/// hook has block that address's calls to ids no hook has (429), and nothing else: its failing call
/// to A answers 401 and its signed one starts a run.
#[tokio::test]
async fn failures_block_one_address_on_one_hook_and_never_a_call_whose_proof_holds() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (wf_a, a, secret_a) = hooked_workflow(&f).await;
    let (wf_b, b, secret_b) = hooked_workflow(&f).await;
    let body = br#"{"ref":"main"}"#.as_slice();
    let now = unix(&h);
    let bad = signed("wfs_not_it", now, body, None);
    // Each signed at its own second: without a delivery id, another call.
    let good = |secret: &str, second: i64| signed(secret, now + second, body, None);
    let (flooder, scanner) = ("192.0.2.4", "192.0.2.5");
    let too_many = (429, json!({ "error": "too many calls" }));
    for _ in 0..10 {
        assert_eq!(call(&f, &a, flooder, &bad, body).await.0, 401);
    }
    assert_eq!(
        call(&f, &a, flooder, &bad, body).await,
        too_many,
        "blocked on A"
    );
    assert_eq!(
        call(&f, &a, flooder, &good(&secret_a, 1), body).await.0,
        202,
        "a call to A whose proof holds"
    );
    assert_eq!(
        call(&f, &b, flooder, &bad, body).await.0,
        401,
        "B counts its own"
    );
    assert_eq!(
        call(&f, &b, flooder, &good(&secret_b, 1), body).await.0,
        202,
        "a call to B"
    );
    let unknown = "wfh_01J9W6ZZZZZZZZZZZZZZZZZZZZ";
    for _ in 0..10 {
        assert_eq!(call(&f, unknown, scanner, &bad, body).await.0, 404);
    }
    assert_eq!(
        call(&f, unknown, scanner, &bad, body).await,
        too_many,
        "blocked on ids no hook has"
    );
    assert_eq!(call(&f, &a, scanner, &bad, body).await.0, 401, "not on A");
    assert_eq!(
        call(&f, &a, scanner, &good(&secret_a, 2), body).await.0,
        202
    );
    finish(&h).await;
    assert_eq!(called_runs(&f, &wf_a).await.len(), 2);
    assert_eq!(called_runs(&f, &wf_b).await.len(), 1);
}

/// A call seen once never starts the workflow again. Its delivery id
/// is signed with its time and its body (`timestamp "." delivery "." body`): the request resent
/// under another `X-Ever-Delivery` fails its proof (401, and once ten have failed within the minute
/// the resending address is blocked on the hook: 429); resent without one, the delivery id moved
/// into its body, its proof holds but the body does not read (400). Resent as it was, it answers
/// the run it started (`duplicate`), blocked address or not. None of the three starts anything or
/// counts against the hook's 60 a minute: after 70 of each within the minute, the sender's own next
/// call starts a run.
#[tokio::test]
async fn a_call_seen_once_never_starts_the_workflow_again() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (wf, hook, secret) = hooked_workflow(&f).await;
    let (sender, replayer) = ("198.51.100.7", "203.0.113.9");
    let now = unix(&h);
    let body = br#"{"ref":"main"}"#.as_slice();
    let seen = signed(&secret, now, body, Some("x-1"));
    let (status, first) = call(&f, &hook, sender, &seen, body).await;
    assert_eq!((status, &first["result"]), (202, &json!("run")), "{first}");
    let mut renamed = seen.clone();
    renamed[2] = Some("x-2".to_owned());
    let moved = [seen[0].clone(), seen[1].clone(), None];
    let moved_body = br#"x-1.{"ref":"main"}"#.as_slice();
    for n in 0..70 {
        let refused = if n < 10 {
            (401, json!({ "error": "unauthorized" }))
        } else {
            (429, json!({ "error": "too many calls" }))
        };
        assert_eq!(
            call(&f, &hook, replayer, &renamed, body).await,
            refused,
            "another delivery id, call {n}"
        );
        let (status, why) = call(&f, &hook, replayer, &moved, moved_body).await;
        assert_eq!(status, 400, "the delivery id moved into the body: {why}");
        let (status, again) = call(&f, &hook, replayer, &seen, body).await;
        assert_eq!(
            (status, &again["result"], &again["run"]),
            (202, &json!("duplicate"), &first["run"]),
            "{again}"
        );
    }
    let next = signed(&secret, now, body, Some("x-3"));
    let (status, started) = call(&f, &hook, sender, &next, body).await;
    assert_eq!(
        (status, &started["result"]),
        (202, &json!("run")),
        "{started}"
    );
    finish(&h).await;
    let deliveries: Vec<String> = called_runs(&f, &wf)
        .await
        .into_iter()
        .map(|(_, _, delivery, _)| delivery)
        .collect();
    assert_eq!(deliveries, ["x-1", "x-3"]);
}

/// A delivery id is one hook's (`hook:<hook>:<delivery>`). After
/// the webhook trigger is removed and added again (a new hook, with a new secret), the same
/// delivery id starts a run, where a key on the trigger's index would answer `duplicate` forever.
#[tokio::test]
async fn a_delivery_id_is_one_hooks_and_a_new_hook_starts_afresh() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let (wf, hook, secret) = hooked_workflow(&f).await;
    let addr = "198.51.100.7";
    let now = unix(&h);
    let body = br#"{"ref":"main"}"#.as_slice();
    let (_, first) = call(
        &f,
        &hook,
        addr,
        &signed(&secret, now, body, Some("d-1")),
        body,
    )
    .await;
    assert_eq!(first["result"], "run", "{first}");
    let mut by_hand = hooked();
    by_hand["triggers"] = json!([{ "kind": "manual" }]);
    f.save_version(&owner, &wf, &by_hand).await.unwrap();
    assert!(f.hooks(&wf).await.unwrap().is_empty(), "its hook is gone");
    f.save_version(&owner, &wf, &hooked()).await.unwrap();
    let again = f.hooks(&wf).await.unwrap()[0].1.clone();
    assert_ne!(again, hook, "a new hook");
    let secret = f.reveal(&owner, &wf, &again).await.unwrap()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, second) = call(
        &f,
        &again,
        addr,
        &signed(&secret, now, body, Some("d-1")),
        body,
    )
    .await;
    assert_eq!(second["result"], "run", "{second}");
    assert_ne!(second["run"], first["run"]);
    finish(&h).await;
}

/// The `(status, reason, repeats)` of `workflow`'s runs, oldest first, with their ids.
async fn rows_with_repeats(
    h: &ProgramHarness,
    workflow: &str,
) -> Vec<(String, String, Option<String>, i32)> {
    sqlx::query_as(
        "SELECT id, status, reason, repeats FROM p_flows.runs WHERE workflow_id = $1
          ORDER BY created_at, id",
    )
    .bind(workflow)
    .fetch_all(h.pool())
    .await
    .unwrap()
}

/// Q-H61-7: a noisy trigger past the limit leaves one row. While the
/// workflow's run acts (`skip_while_running`), 1,000 events of one debounce key (`main`, no
/// debounce) each ask for a run: one `skipped` (`running`) row counts the other 999 (`repeats`,
/// on the run view), with one `flows.run.skipped` event and one audit row. Control: an event of
/// another key gets a row of its own, and once a minute has passed the same key does too.
#[tokio::test]
async fn a_noisy_trigger_past_the_limit_leaves_one_skipped_row_counting_its_repeats() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let owner = f.owner_principal();
    let mut doc = evented(json!({ "kind": "test.event", "filter": { "name": "noisy" } }));
    doc["settings"] = json!({ "concurrency": "skip_while_running" });
    let wf = f.save(&owner, &doc).await.unwrap();
    kinds.backup.script(0, true, 1000);
    let noisy =
        |n: i64, bucket: &str| event(&f, json!({ "name": "noisy", "n": n, "bucket": bucket }));
    f.deliver(&noisy(0, "main")).await.unwrap();
    finish(&h).await;
    for n in 1..=1000 {
        f.deliver(&noisy(n, "main")).await.unwrap();
    }
    f.deliver(&noisy(1001, "other")).await.unwrap();
    h.advance(Duration::from_secs(61));
    f.deliver(&noisy(1002, "main")).await.unwrap();
    let rows = rows_with_repeats(&h, &wf).await;
    let shape: Vec<(&str, Option<&str>, i32)> = rows
        .iter()
        .map(|(_, status, reason, repeats)| (status.as_str(), reason.as_deref(), *repeats))
        .collect();
    let running = Some("running");
    assert_eq!(
        shape,
        [
            ("running", None, 0),
            ("skipped", running, 999),
            ("skipped", running, 0),
            ("skipped", running, 0),
        ]
    );
    let gathered = &rows[1].0;
    assert_eq!(events(&h, "flows.run.skipped", gathered).await, 1);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'flows.run' AND data->>'run' = $1",
    )
    .bind(gathered)
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(audited, 1);
    assert_eq!(f.view(gathered).await.unwrap()["repeats"], 999);
    // The 999 repeats keep no gathered delivery each (an event's firing is
    // remembered in `p_flows.trigger_deliveries`, which forgets it after a week).
    assert_eq!(gathered_rows(&h, &wf).await, 0);
    kinds.backup.script(0, true, 0);
    for _ in 0..10 {
        h.advance(Duration::from_secs(2));
        finish(&h).await;
    }
}

/// A burst in one workspace holds a worker
/// for one batch at a time. The consumer records 300 events of workspace A, then one of workspace
/// B; one worker drives the programs one at a time, the one due first first, as time passes (a
/// millisecond a drive). B's run starts while A's inbox still holds all but one or two of A's
/// batches (50 events each): A's program parks after each batch, behind every program due before
/// it. None of A's events is lost. Were A's whole inbox taken in one drive, B's
/// trigger would wait for all 300: with as many bursts as workers, every other workspace would
/// wait.
#[tokio::test]
async fn a_burst_holds_a_worker_for_one_batch_at_a_time() {
    const BURST: i64 = 300;
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let other = Fixture::new(&h).await.unwrap();
    test_event(&other);
    let backup = StepKindSpec {
        on: OnRule::Resource(&[]),
        permission: "test:run",
        ..StepKindSpec::new("backup", "test", "backup")
    };
    assert!(
        other
            .steps()
            .register(backup, Runner::Code(Recording::new(json!({}))))
            .taken()
    );
    let on_burst = evented(json!({ "kind": "test.event", "filter": { "name": "burst" } }));
    let a = f.save(&f.owner_principal(), &on_burst).await.unwrap();
    let b = other
        .save(&other.owner_principal(), &on_burst)
        .await
        .unwrap();
    for n in 0..BURST {
        f.record(&event(&f, json!({ "name": "burst", "n": n })))
            .await
            .unwrap();
    }
    other
        .record(&event(&other, json!({ "name": "burst", "n": 0 })))
        .await
        .unwrap();
    let pending = |workspace: WorkspaceId| {
        let pool = h.pool().clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM p_flows.inbox WHERE workspace_id = $1",
            )
            .bind(workspace.to_string())
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let started = |workflow: String| {
        let pool = h.pool().clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM p_flows.runs WHERE workflow_id = $1")
                .bind(workflow)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let began = std::time::Instant::now();
    let mut left = None;
    for _ in 0..1000 {
        h.advance(Duration::from_millis(1));
        h.engine().run_due(1).await.unwrap();
        if started(b.clone()).await == 1 {
            left = Some(pending(f.workspace).await);
            break;
        }
    }
    let b_waited = began.elapsed();
    let left = left.expect("B's run started");
    assert!(
        left >= BURST - 2 * 50,
        "B's trigger was taken within two of A's batches: {left} of A's {BURST} events still wait"
    );
    // The rest of A's inbox, a batch a drive of its program.
    let program: String =
        sqlx::query_scalar("SELECT program_id FROM p_flows.inbox_drains WHERE workspace_id = $1")
            .bind(f.workspace.to_string())
            .fetch_one(h.pool())
            .await
            .unwrap();
    let program = ProgramId::parse(&program).unwrap();
    let rest = std::time::Instant::now();
    let mut batches = 0_u32;
    for _ in 0..20 {
        if pending(f.workspace).await == 0 {
            break;
        }
        h.advance(Duration::from_millis(1));
        h.engine().run_program(&program).await.unwrap();
        batches += 1;
    }
    let rest = rest.elapsed();
    #[expect(
        clippy::print_stderr,
        reason = "the measurement this test records, read from the test's output"
    )]
    {
        eprintln!(
            "B's trigger was taken {b_waited:?} after the worker began, {left} of A's \
             {BURST} events still waiting; those {left} took {rest:?} in {batches} batches"
        );
    }
    assert_eq!(pending(f.workspace).await, 0, "A's inbox emptied");
    assert_eq!(
        started(a.clone()).await,
        BURST,
        "none of A's events is lost"
    );
    assert_eq!(started(b.clone()).await, 1);
}

/// The id of the `flows.inbox` program `workspace`'s drain names.
async fn inbox_program(h: &ProgramHarness, workspace: WorkspaceId) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT program_id FROM p_flows.inbox_drains WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_optional(h.pool())
    .await
    .unwrap()
    .flatten()
}

/// A recorded event always has a program to take it. Starting the workspace's
/// `flows.inbox` program fails once (an injected error on its insert, as a pool timeout or a
/// dropped connection would): the consumer's call fails and records nothing, so its next try
/// records the event again and starts the program, and the event runs. Were the event
/// recorded on its own and the start after, the next try would find it recorded and start
/// nothing, so it would wait for the workspace's next event.
#[tokio::test]
async fn a_recorded_event_always_has_a_program_to_take_it() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let wf = f
        .save(
            &f.owner_principal(),
            &evented(json!({ "kind": "test.event", "filter": { "name": "tagged" } })),
        )
        .await
        .unwrap();
    for sql in [
        "CREATE OR REPLACE FUNCTION public.test_no_start() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'injected' USING ERRCODE = '08006'; END $$",
        "CREATE TRIGGER test_no_start BEFORE INSERT ON one_program
           FOR EACH ROW WHEN (NEW.kind = 'flows.inbox') EXECUTE FUNCTION public.test_no_start()",
    ] {
        sqlx::query(sql).execute(h.pool()).await.unwrap();
    }
    let tagged = event(&f, json!({ "name": "tagged", "n": 1 }));
    let failed = f.record(&tagged).await;
    assert!(failed.is_err(), "the start failed: {failed:?}");
    sqlx::query("DROP TRIGGER test_no_start ON one_program")
        .execute(h.pool())
        .await
        .unwrap();
    // The consumer tries the event again.
    f.record(&tagged).await.unwrap();
    assert!(
        inbox_program(&h, f.workspace).await.is_some(),
        "a program takes it"
    );
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1)]);
    assert_eq!(kinds.backup.total(), 1);
}

/// A `flows.inbox` program that fails for good hands its inbox to a new one
/// when events still wait. Its inbox cannot be read (the table is renamed away) on what is set to
/// be its last try, so it fails; its handover (`on_fail`) tries again until the inbox reads, then
/// starts a new program, which takes the event: it runs. Otherwise the event would wait for
/// the workspace's next event, and with it every later one, with nothing to say so.
#[tokio::test]
async fn a_failed_inbox_program_hands_its_events_to_a_new_one() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let wf = f
        .save(
            &f.owner_principal(),
            &evented(json!({ "kind": "test.event", "filter": { "name": "tagged" } })),
        )
        .await
        .unwrap();
    f.record(&event(&f, json!({ "name": "tagged", "n": 1 })))
        .await
        .unwrap();
    let first = inbox_program(&h, f.workspace).await.expect("its program");
    sqlx::query("UPDATE one_program SET attempts = 99999 WHERE id = $1")
        .bind(&first)
        .execute(h.pool())
        .await
        .unwrap();
    sqlx::query("ALTER TABLE p_flows.inbox RENAME TO inbox_away")
        .execute(h.pool())
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    sqlx::query("ALTER TABLE p_flows.inbox_away RENAME TO inbox")
        .execute(h.pool())
        .await
        .unwrap();
    h.advance(Duration::from_mins(10));
    finish(&h).await;
    let ended: String = sqlx::query_scalar("SELECT status FROM one_program WHERE id = $1")
        .bind(&first)
        .fetch_one(h.pool())
        .await
        .unwrap();
    assert_eq!(ended, "failed");
    assert_eq!(fired(&f, &wf).await, [ran(1)], "a new program took it");
    assert_eq!(kinds.backup.total(), 1);
}

/// A drain whose program ended without handing over (it ended `failed` before
/// it ever ran) is given a new program by the workspace's next event, which takes both events.
/// Otherwise the next event would only count on the ended program, and neither would run.
#[tokio::test]
async fn an_ended_inbox_program_is_replaced_at_the_next_event() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let wf = f
        .save(
            &f.owner_principal(),
            &evented(json!({ "kind": "test.event", "filter": { "name": "tagged" } })),
        )
        .await
        .unwrap();
    f.record(&event(&f, json!({ "name": "tagged", "n": 1 })))
        .await
        .unwrap();
    let first = inbox_program(&h, f.workspace).await.expect("its program");
    sqlx::query("UPDATE one_program SET status = 'failed', ended_at = now() WHERE id = $1")
        .bind(&first)
        .execute(h.pool())
        .await
        .unwrap();
    f.record(&event(&f, json!({ "name": "tagged", "n": 2 })))
        .await
        .unwrap();
    let second = inbox_program(&h, f.workspace).await.expect("a program");
    assert_ne!(second, first, "replaced");
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1), ran(2)]);
    assert_eq!(kinds.backup.total(), 2);
}

/// An event recorded while the workspace's `flows.inbox` program ends is
/// taken. The record's transaction bumps the drain's generation and adds the event, and stays
/// open while the program empties its inbox: the program's end waits on the drain's row, then
/// finds the generation moved, looks again, and takes the event. Control (the red run): without
/// the generation in the end's condition, the program ends and the event is left with no program.
#[tokio::test]
async fn an_event_recorded_while_the_inbox_program_ends_is_taken() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    test_event(&f);
    let wf = f
        .save(
            &f.owner_principal(),
            &evented(json!({ "kind": "test.event", "filter": { "name": "tagged" } })),
        )
        .await
        .unwrap();
    f.record(&event(&f, json!({ "name": "tagged", "n": 1 })))
        .await
        .unwrap();
    let late = event(&f, json!({ "name": "tagged", "n": 2 }));
    let mut record = h.pool().begin().await.unwrap();
    sqlx::query(
        "UPDATE p_flows.inbox_drains SET generation = generation + 1 WHERE workspace_id = $1",
    )
    .bind(f.workspace.to_string())
    .execute(&mut *record)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO p_flows.inbox (workspace_id, event_id, event_seq, event_topic, event_type,
                                    event_at, event_data)
         VALUES ($1, $2, 1, $3, 'test.event', now(), $4)",
    )
    .bind(f.workspace.to_string())
    .bind(late.id.to_string())
    .bind(late.topic.as_str())
    .bind(&late.data)
    .execute(&mut *record)
    .await
    .unwrap();
    let commit_once_it_waits = async {
        let deadline = std::time::Instant::now() + Duration::from_mins(2);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(h.pool())
            .await
            .unwrap();
            if waiting > 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the program's end never waited on the drain"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        record.commit().await.unwrap();
    };
    tokio::join!(finish(&h), commit_once_it_waits);
    finish(&h).await;
    assert_eq!(fired(&f, &wf).await, [ran(1), ran(2)]);
    assert_eq!(kinds.backup.total(), 2);
}

/// A gathered repeat keeps its delivery. While the workflow's run acts
/// (`skip_while_running`), delivery d-1 is recorded `skipped` (`running`) and d-2 gathers into
/// that row. d-2 sent again answers `duplicate` with that row and counts nothing (`repeats` stays
/// 1); once the workflow no longer runs, d-2 sent again still starts nothing. Gathered again,
/// the resend would start, once nothing ran, a run the first call never did.
#[tokio::test]
async fn a_gathered_delivery_sent_again_answers_duplicate() {
    let Some((h, f, kinds)) = setup().await else {
        return;
    };
    let owner = f.owner_principal();
    let mut doc = hooked();
    doc["settings"] = json!({ "concurrency": "skip_while_running" });
    let wf = f.save(&owner, &doc).await.unwrap();
    let hook = f.hooks(&wf).await.unwrap()[0].1.clone();
    let revealed = f.reveal(&owner, &wf, &hook).await.unwrap();
    let secret = revealed["secret"].as_str().unwrap().to_owned();
    kinds.backup.script(0, true, 1000);
    let addr = "198.51.100.7";
    let body = br#"{"ref":"main"}"#.as_slice();
    let now = unix(&h);
    let send = |at: i64, delivery: &'static str| signed(&secret, at, body, Some(delivery));
    let (_, first) = call(&f, &hook, addr, &send(now, "d-0"), body).await;
    assert_eq!(first["result"], "run", "{first}");
    finish(&h).await;
    let (_, skipped) = call(&f, &hook, addr, &send(now, "d-1"), body).await;
    assert_eq!(skipped["result"], "skipped", "{skipped}");
    let (_, gathered) = call(&f, &hook, addr, &send(now, "d-2"), body).await;
    assert_eq!(
        (&gathered["result"], &gathered["run"]),
        (&json!("skipped"), &skipped["run"]),
        "gathered: {gathered}"
    );
    let (_, again) = call(&f, &hook, addr, &send(now + 9, "d-2"), body).await;
    assert_eq!(
        (&again["result"], &again["run"]),
        (&json!("duplicate"), &skipped["run"]),
        "{again}"
    );
    let repeats = || async {
        rows_with_repeats(&h, &wf)
            .await
            .iter()
            .map(|(_, status, _, repeats)| (status.clone(), *repeats))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        repeats().await,
        [("running".to_owned(), 0), ("skipped".to_owned(), 1)]
    );
    kinds.backup.script(0, true, 0);
    for _ in 0..10 {
        h.advance(Duration::from_secs(2));
        finish(&h).await;
    }
    let (_, later) = call(&f, &hook, addr, &send(unix(&h), "d-2"), body).await;
    assert_eq!(
        (&later["result"], &later["run"]),
        (&json!("duplicate"), &skipped["run"]),
        "nothing runs now, and still nothing starts: {later}"
    );
    assert_eq!(
        repeats().await,
        [("succeeded".to_owned(), 0), ("skipped".to_owned(), 1)]
    );
    assert_eq!(gathered_rows(&h, &wf).await, 1, "d-2's");

    // A week and a day later, the next gathered call forgets d-2's row,
    // whose run is older than the window an event's delivery is remembered for.
    h.advance(Duration::from_hours(24 * 8));
    kinds.backup.script(0, true, 1000);
    let now = unix(&h);
    let (_, started) = call(&f, &hook, addr, &send(now, "d-3"), body).await;
    assert_eq!(started["result"], "run", "{started}");
    finish(&h).await;
    let (_, skipped) = call(&f, &hook, addr, &send(now, "d-4"), body).await;
    assert_eq!(skipped["result"], "skipped", "{skipped}");
    let (_, gathered) = call(&f, &hook, addr, &send(now, "d-5"), body).await;
    assert_eq!(gathered["run"], skipped["run"], "gathered: {gathered}");
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT dedupe_key FROM p_flows.gathered_deliveries WHERE workflow_id = $1",
    )
    .bind(&wf)
    .fetch_all(h.pool())
    .await
    .unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(kept[0].ends_with(":d-5"), "{kept:?}");
    kinds.backup.script(0, true, 0);
    for _ in 0..10 {
        h.advance(Duration::from_secs(2));
        finish(&h).await;
    }
}

/// The gathered deliveries kept for `workflow`.
async fn gathered_rows(h: &ProgramHarness, workflow: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM p_flows.gathered_deliveries WHERE workflow_id = $1")
        .bind(workflow)
        .fetch_one(h.pool())
        .await
        .unwrap()
}

impl FakeSecrets {
    /// A workspace secret set again at `at`: its old `value` is kept as retired.
    fn retire(&self, name: &str, value: &str, at: time::OffsetDateTime) {
        self.retired
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name.to_owned(), value.to_owned(), at));
        self.moved();
    }
}

/// The old value of a workspace secret set again, which a step prints.
const OLD_SECRET: &str = "old-token-t28t-0123456789";

/// Makes `run` look as if it was made and began at `at`.
async fn began_at(h: &ProgramHarness, run: &str, at: time::OffsetDateTime) {
    sqlx::query("UPDATE p_flows.runs SET created_at = $2, started_at = $2 WHERE id = $1")
        .bind(run)
        .bind(at)
        .execute(h.pool())
        .await
        .unwrap();
}

/// Moves the clock ten seconds at a time until the talking steps have ended (each ends on its
/// second poll).
async fn talk_through(h: &ProgramHarness) {
    for _ in 0..6 {
        h.advance(Duration::from_secs(10));
        finish(h).await;
    }
}

/// A replay counts from its original's start for the values its steps may hold. The
/// original began seven days less a minute before the replay starts; a workspace secret was set
/// again a day before that, after the original began; and the workspace's redactor was built since,
/// with no run going, so it read nothing retired. The replay's later step prints the old value, as
/// a copied output of the original's would hold it: hidden. Were the redactor's reach counted from
/// the replay's own start, the kept redactor would serve it and keep the old value. (The retired
/// record stays while the replay goes: the bound's sum is under `RETIRED_KEPT`, checked where it is
/// defined.) Control: built again with no run going, the redactor read nothing retired; the
/// replay's filter did.
#[tokio::test]
async fn a_replay_hides_a_value_retired_since_its_original_began() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let (original, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    talk_through(&h).await;
    assert_eq!(f.view(&original).await.unwrap()["status"], "succeeded");
    let now = h.clock().now();
    began_at(
        &h,
        &original,
        now - time::Duration::days(7) + time::Duration::minutes(1),
    )
    .await;
    secrets.retire("OLD_TOKEN", OLD_SECRET, now - time::Duration::days(1));
    // The set moved the workspace's values, so the redactor is built again here, with no run going.
    secrets
        .retired_reads
        .store(0, std::sync::atomic::Ordering::Relaxed);
    f.workspace_redactor().await.unwrap();
    let retired_reads = || {
        secrets
            .retired_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    assert_eq!(
        retired_reads(),
        0,
        "control: with no run going, nothing retired is read"
    );
    talker.also(OLD_SECRET, OLD_SECRET);
    let replayed = f
        .replay(&owner, &original, Some("free"), false)
        .await
        .unwrap();
    let replay = replayed["run"].as_str().unwrap().to_owned();
    finish(&h).await;
    talk_through(&h).await;
    assert_eq!(f.view(&replay).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &replay).await;
    assert!(kept.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in &kept {
        assert!(!line.contains(OLD_SECRET), "{step}: {line}");
    }
    assert!(
        retired_reads() > 0,
        "control: the replay's filter read what was retired"
    );
}

/// A kept redactor reaches back only as far as its build read, not as far as
/// it was asked. A replay R1 of an ended run is going, so a use of the workspace's redactor asks
/// for the values retired since the original began; R1 ends while that build reads the current
/// pages, so it reads nothing retired. The original is replayed again (R2, the same origin), and
/// its later step prints a value retired since the original began: hidden. Were the build to keep
/// the reach it was asked for and serve R2, the old value would be kept. Control: the build read
/// nothing retired.
#[tokio::test]
async fn a_redactor_built_as_a_replay_ends_does_not_serve_the_next_replay() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let (_wf, original) = a_talking_run(&h, &f).await;
    let now = h.clock().now();
    began_at(&h, &original, now - time::Duration::days(2)).await;
    secrets.retire("OLD_TOKEN", OLD_SECRET, now - time::Duration::days(1));
    let first = f
        .replay(&owner, &original, Some("free"), false)
        .await
        .unwrap();
    let first = first["run"].as_str().unwrap().to_owned();
    finish(&h).await;
    assert_eq!(f.view(&first).await.unwrap()["status"], "running");
    // The workspace's values move, so the next use builds again; R1 ends while it reads.
    secrets.moved();
    let retired_reads = || {
        secrets
            .retired_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let reads = retired_reads();
    let (began, release) = secrets.hold_next_page();
    let ((), built) = tokio::join!(
        async {
            began.notified().await;
            sqlx::query(
                "UPDATE p_flows.runs SET status = 'succeeded', finished_at = $2 WHERE id = $1",
            )
            .bind(&first)
            .bind(h.clock().now())
            .execute(h.pool())
            .await
            .unwrap();
            release.notify_one();
        },
        f.workspace_redactor()
    );
    built.unwrap();
    assert_eq!(
        retired_reads(),
        reads,
        "control: with R1 ended, the build read nothing retired"
    );
    talker.also(OLD_SECRET, OLD_SECRET);
    let second = f
        .replay(&owner, &original, Some("free"), false)
        .await
        .unwrap();
    let second = second["run"].as_str().unwrap().to_owned();
    finish(&h).await;
    talk_through(&h).await;
    let kept = lines(&f, &second).await;
    assert!(kept.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in &kept {
        assert!(!line.contains(OLD_SECRET), "{step}: {line}");
    }
}

/// A child run counts from its parent's start for the values its steps may hold,
/// after its parent ended. The parent's first step talks for ten minutes before the child starts;
/// a workspace secret was set again five minutes into the parent's run; then the parent's row
/// ends while the child goes on (as a parent's exception may leave it), the workspace's values
/// move, and the child's step prints the old value on its next looks: hidden. Were the reach
/// counted from the child's own start once its parent ended, the old value would be kept.
#[tokio::test]
async fn a_child_run_hides_a_value_retired_since_its_parent_began() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let child = f.save(&owner, &talking()).await.unwrap();
    let parent = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Parent",
                "steps": {
                    "first": { "kind": "talk_free" },
                    "child": { "kind": "run_workflow", "with": { "workflow": child, "inputs": { "app": "res_app" } } }
                },
                "edges": [{ "from": "first", "to": "child", "when": "success" }]
            }),
        )
        .await
        .unwrap();
    let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
    finish(&h).await;
    let began = h.clock().now();
    secrets.retire("OLD_TOKEN", OLD_SECRET, began + time::Duration::minutes(5));
    talker.also(OLD_SECRET, "");
    let mut child_run = None;
    for _ in 0..6 {
        h.advance(Duration::from_secs(600));
        finish(&h).await;
        child_run = sqlx::query_scalar("SELECT id FROM p_flows.runs WHERE parent_run = $1")
            .bind(&run)
            .fetch_optional(h.pool())
            .await
            .unwrap();
        if child_run.is_some() {
            break;
        }
    }
    let child_run: String = child_run.expect("the child run started");
    sqlx::query("UPDATE p_flows.runs SET status = 'canceled', finished_at = $2 WHERE id = $1")
        .bind(&run)
        .bind(h.clock().now())
        .execute(h.pool())
        .await
        .unwrap();
    secrets.moved();
    talk_through(&h).await;
    let kept = lines(&f, &child_run).await;
    assert!(
        kept.iter().any(|(_, line)| line.starts_with("poll")),
        "{kept:?}"
    );
    for (step, line) in &kept {
        assert!(!line.contains(OLD_SECRET), "{step}: {line}");
    }
}

impl FakeSecrets {
    /// The secrets plugin's purge at `now`: the records of values retired more than
    /// [`RETIRED_KEPT`](ever_one_secrets_api::config::RETIRED_KEPT) before it go.
    fn purge(&self, now: time::OffsetDateTime) {
        let kept = time::Duration::try_from(ever_one_secrets_api::config::RETIRED_KEPT).unwrap();
        self.retired
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(_, _, at)| *at >= now - kept);
    }
}

/// The runs of `workflow`, as the list shows them.
async fn run_count(f: &Fixture, workflow: &str) -> usize {
    f.list(workflow).await.unwrap()["runs"]
        .as_array()
        .unwrap()
        .len()
}

/// A talking run of a new workflow that has ended.
async fn a_talking_run(h: &ProgramHarness, f: &Fixture) -> (String, String) {
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(h).await;
    talk_through(h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    (wf, run)
}

/// At the replay's hard deadline, a value retired since the original began is still
/// hidden when a step prints it eight days after the replay started. The original began seven
/// days less a minute before the replay; a workspace secret was set again a minute after the
/// original began; the secrets plugin's purge runs eight days after the replay started, less a
/// minute, and the step's look follows, so a `RETIRED_KEPT` under fifteen days less three minutes
/// drops the record (set again a day before the replay, fourteen days kept it).
/// Were records kept eight days (`RETIRED_KEPT`), the purge would have dropped this one and the
/// old value would be kept. Control: the late look prints it, hidden.
#[tokio::test]
async fn a_replay_hides_at_its_hard_deadline_a_value_retired_since_its_original_began() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let (_wf, original) = a_talking_run(&h, &f).await;
    let now = h.clock().now();
    let origin = now - time::Duration::days(7) + time::Duration::minutes(1);
    began_at(&h, &original, origin).await;
    secrets.retire("OLD_TOKEN", OLD_SECRET, origin + time::Duration::minutes(1));
    talker.also(OLD_SECRET, OLD_SECRET);
    let replay = f
        .replay(&owner, &original, Some("free"), false)
        .await
        .unwrap();
    let replay = replay["run"].as_str().unwrap().to_owned();
    finish(&h).await;
    let early = lines(&f, &replay).await.len();
    h.advance(Duration::from_hours(8 * 24) - Duration::from_mins(1));
    secrets.purge(h.clock().now());
    f.forget_log_filters();
    finish(&h).await;
    let kept = lines(&f, &replay).await;
    let late: Vec<&String> = kept[early..]
        .iter()
        .filter(|(step, line)| step == "free" && line.starts_with("poll"))
        .map(|(_, line)| line)
        .collect();
    assert!(!late.is_empty(), "a late look: {kept:?}");
    for line in &late {
        assert_eq!(line.matches("[redacted:").count(), 2, "control: {line}");
    }
    for (step, line) in &kept {
        assert!(!line.contains(OLD_SECRET), "{step}: {line}");
    }
}

/// A replay counts from the start of the oldest run above it, and is refused
/// more than seven days after it, `replay_too_old` (409), no run made: a replay of a run that began
/// eight days ago, and a replay of a replay of it (made when it had begun six days ago). Control:
/// that replay, six days after, starts.
#[tokio::test]
async fn a_replay_more_than_seven_days_after_its_oldest_run_began_is_refused() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, _secrets) = talkers(&f);
    let owner = f.owner_principal();
    let (wf, original) = a_talking_run(&h, &f).await;
    let now = h.clock().now();
    began_at(&h, &original, now - time::Duration::days(6)).await;
    let first = f
        .replay(&owner, &original, Some("free"), false)
        .await
        .unwrap();
    let first = first["run"].as_str().unwrap().to_owned();
    finish(&h).await;
    talk_through(&h).await;
    assert_eq!(
        f.view(&first).await.unwrap()["status"],
        "succeeded",
        "control"
    );
    // Two days on, the original began eight days ago.
    h.advance(Duration::from_hours(2 * 24));
    let made = run_count(&f, &wf).await;
    for run in [&original, &first] {
        let refused = f
            .replay(&owner, run, Some("free"), false)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, OneError::Conflict(_))
                && refused.to_string().contains("replay_too_old"),
            "{run}: {refused}"
        );
    }
    assert_eq!(run_count(&f, &wf).await, made, "no run made");
}

/// A replay asked for six days after its original began, still waiting its turn when
/// the seventh day has passed, is refused as it starts, `replay_too_old`, nothing of it run.
#[tokio::test]
async fn a_replay_still_waiting_past_seven_days_is_refused_as_it_starts() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (talker, _secrets) = talkers(&f);
    let owner = f.owner_principal();
    let (_wf, original) = a_talking_run(&h, &f).await;
    let now = h.clock().now();
    began_at(&h, &original, now - time::Duration::days(6)).await;
    let replay = f
        .replay(&owner, &original, Some("free"), false)
        .await
        .unwrap();
    let replay = replay["run"].as_str().unwrap().to_owned();
    let starts = *talker.starts.lock().unwrap_or_else(PoisonError::into_inner);
    // A day and a minute pass before its program first runs.
    h.advance(Duration::from_hours(24) + Duration::from_mins(1));
    finish(&h).await;
    talk_through(&h).await;
    let view = f.view(&replay).await.unwrap();
    assert_eq!(view["status"], "refused", "{view}");
    assert!(view.to_string().contains("replay_too_old"), "{view}");
    assert_eq!(
        *talker.starts.lock().unwrap_or_else(PoisonError::into_inner),
        starts,
        "nothing of it ran"
    );
}

/// A child run is held to the same bound. A `run_workflow` step that would start one
/// more than seven days after the oldest run above it began fails with `replay_too_old`, and no
/// child run is made. Control: six days after, the child starts.
#[tokio::test]
async fn a_child_run_more_than_seven_days_after_its_oldest_run_began_is_refused() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, _secrets) = talkers(&f);
    let owner = f.owner_principal();
    let child = f.save(&owner, &talking()).await.unwrap();
    let parent = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Parent",
                "steps": {
                    "first": { "kind": "talk_free" },
                    "child": { "kind": "run_workflow", "with": { "workflow": child, "inputs": { "app": "res_app" } } }
                },
                "edges": [{ "from": "first", "to": "child", "when": "success" }]
            }),
        )
        .await
        .unwrap();
    for (days, starts) in [(8, false), (6, true)] {
        let (run, _) = f.run(&owner, &parent, &json!({})).await.unwrap();
        finish(&h).await;
        began_at(&h, &run, h.clock().now() - time::Duration::days(days)).await;
        talk_through(&h).await;
        let children: i64 =
            sqlx::query_scalar("SELECT count(*) FROM p_flows.runs WHERE parent_run = $1")
                .bind(&run)
                .fetch_one(h.pool())
                .await
                .unwrap();
        let view = f.view(&run).await.unwrap();
        if starts {
            assert_eq!(children, 1, "control, six days: {view}");
        } else {
            assert_eq!(children, 0, "eight days: {view}");
            assert_eq!(view["status"], "failed", "{view}");
            assert!(view.to_string().contains("replay_too_old"), "{view}");
        }
    }
}

/// What these tests allow one redactor of a step's filter: 64 KiB of patterns, so the workspace's
/// value and the resource's fit, and the workspace's thousand ([`Secrets::Many`]) do not.
const SMALL_BUDGET: Budget = Budget {
    bytes: 64 << 10,
    patterns: 1 << 20,
};

/// Whether `line` is the line kept in place of a step's lines when the workspace's values pass
/// [`SMALL_BUDGET`]: it names the part that passed, the bound and what was counted.
fn past_budget(line: &str) -> bool {
    line.starts_with(concat!(
        "[log lines withheld: the secret values of the workspace pass the filter's budget ",
        "(65536 bytes of patterns, or 1048576 patterns; "
    )) && line.ends_with(" patterns counted)]")
}

/// The notices `workspace`'s members were sent that a part of its filters passes its budget.
async fn withheld_notices(h: &ProgramHarness, workspace: WorkspaceId) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'flows.filter.withheld' AND topic = $1
          ORDER BY seq",
    )
    .bind(format!("flows:{workspace}"))
    .fetch_all(h.pool())
    .await
    .unwrap()
}

/// The workspace's current values pass the
/// filter's budget, so its redactor builds nothing, and every step's lines, on a resource or not,
/// are withheld with a marker that names the budget. Control: under the budget, a run keeps its
/// lines, redacted, with no marker.
#[tokio::test]
async fn values_past_the_budget_withhold_every_steps_lines_saying_so() {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_mins(1))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let (under, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    talk_through(&h).await;
    assert_eq!(f.view(&under).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &under).await;
    assert!(kept.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in &kept {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
        assert!(
            line.contains("plain-word") && !line.contains("withheld"),
            "control: {step}: {line}"
        );
    }

    assert!(
        withheld_notices(&h, f.workspace).await.is_empty(),
        "control: no notice under the budget"
    );

    secrets.set(Secrets::Many);
    let (over, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    talk_through(&h).await;
    assert_eq!(f.view(&over).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &over).await;
    assert!(kept.iter().any(|(step, _)| step == "on_app"), "{kept:?}");
    assert!(kept.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in &kept {
        assert!(past_budget(line), "{step}: {line}");
    }
    // The workspace's members are told, once for the build, which part
    // passed which bound and what was counted.
    let told = withheld_notices(&h, f.workspace).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (
            &told[0]["id"],
            &told[0]["part"],
            &told[0]["bound"],
            &told[0]["budget_bytes"]
        ),
        (
            &json!(f.workspace.to_string()),
            &json!("workspace"),
            &json!("budget"),
            &json!(65_536)
        ),
        "{told:?}"
    );
    assert!(
        told[0]["bytes"].as_u64().is_some_and(|b| b > 65_536)
            && told[0]["patterns"].as_u64().is_some_and(|p| p > 0),
        "{told:?}"
    );
}

/// A workspace's redactor past its budget is built again once what took
/// it past counts no more. Values retired while a run goes take the workspace's build past the
/// budget; that run ends, and a run started an hour later reads back no further than its start:
/// its lines are kept, redacted. Were the redactor that withheld still held, reaching back, the
/// later run's lines would be withheld too, until the workspace's values next changed.
/// Control: the first run's lines after the retirements are withheld.
#[tokio::test]
async fn a_build_past_the_budget_is_built_again_once_what_passed_it_counts_no_more() {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_mins(1))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let now = h.clock().now();
    began_at(&h, &run, now - time::Duration::hours(1)).await;
    for n in 0..600 {
        secrets.retire(
            &format!("OLD_{n:03}"),
            &format!("old-value-{n:03}-k3v9q"),
            now - time::Duration::minutes(30),
        );
    }
    let before = lines(&f, &run).await.len();
    talk_through(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let first = lines(&f, &run).await;
    assert!(
        first[before..].iter().all(|(_, line)| past_budget(line)),
        "control: {first:?}"
    );
    let (later, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    talk_through(&h).await;
    assert_eq!(f.view(&later).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &later).await;
    assert!(kept.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in &kept {
        assert!(
            line.contains("plain-word")
                && !line.contains("withheld")
                && !line.contains(RESOURCE_SECRET)
                && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
    }
}

/// The run view withholds a trigger's fields when the workspace's
/// values pass the budget, rather than show the copy filtered when the run was recorded (which
/// does not hide a value made a secret since). Control: under the budget, the field is shown, its
/// secret hidden.
#[tokio::test]
async fn past_the_budget_a_runs_trigger_fields_are_withheld() {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_mins(1))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Pushed",
                "triggers": [{ "kind": "test.pushed" }],
                "steps": { "on_app": { "kind": "talk", "on": { "resource": "res_app" } } }
            }),
        )
        .await
        .unwrap();
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let (run, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    talk_through(&h).await;
    let view = f.view(&run).await.unwrap();
    assert_eq!(view["status"], "succeeded", "{view}");
    let shown = view["trigger"]["fields"]["app"]
        .as_str()
        .unwrap_or_default();
    assert!(
        shown.contains("plain-word") && !shown.contains(RESOURCE_SECRET),
        "control: {view}"
    );
    secrets.set(Secrets::Many);
    f.forget_log_filters();
    let view = f.view(&run).await.unwrap();
    let fields = &view["trigger"]["fields"];
    assert!(
        fields.get("app").is_none()
            && fields["_withheld"]
                .as_str()
                .is_some_and(|w| w.contains("pass the filter's budget")),
        "{view}"
    );
}

/// Past the budget, what a step shows people besides its lines is
/// withheld with the budget's marker: its outputs on the run view, what it tells people (title
/// and body; the link dropped), and the run's reason, not only the lines.
/// Control: under the budget, its outputs and what it tells people show.
#[tokio::test]
async fn past_the_budget_outputs_notices_and_reasons_are_withheld_saying_so() {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_mins(1))).await
    else {
        return;
    };
    let (talker, secrets) = talkers(&f);
    chatty(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &one_chatty()).await.unwrap();
    let talking_wf = f.save(&owner, &talking()).await.unwrap();
    for case in ["control", "past"] {
        if case == "past" {
            secrets.set(Secrets::Many);
        }
        let (run, _) = f
            .run(&owner, &wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        for _ in 0..5 {
            h.advance(Duration::from_secs(1));
            finish(&h).await;
        }
        let view = f.view(&run).await.unwrap();
        let outputs = &attempt(&view, "go", 1)["outputs"];
        let told: Vec<Value> = sqlx::query_scalar(
            "SELECT data FROM one_outbox WHERE event_type = 'notify.requested' AND data->>'request_key' = $1",
        )
        .bind(format!("{run}:go:1"))
        .fetch_all(h.pool())
        .await
        .unwrap();
        assert!(!told.is_empty(), "{case}: {view}");
        if case == "control" {
            assert_eq!(outputs["said"], "plain-word", "control: {view}");
            assert!(
                told.iter().all(|t| t["title"] == "plain-word"),
                "control: {told:?}"
            );
            continue;
        }
        let budget = "the secret values of the workspace pass the filter's budget";
        assert!(
            outputs.get("said").is_none()
                && outputs["_withheld"]
                    .as_str()
                    .is_some_and(|w| w.contains(budget)),
            "{view}"
        );
        assert!(
            told.iter().all(|t| {
                t["title"].as_str().is_some_and(|w| w.contains(budget))
                    && t["body"].as_str().is_none_or(|w| w.contains(budget))
                    && t["href"].is_null()
            }),
            "{told:?}"
        );
        // A run whose program gave up, as the engine keeps its reason.
        talker.ends_after(100);
        let (stuck, program) = f
            .run(&owner, &talking_wf, &json!({ "app": "res_app" }))
            .await
            .unwrap();
        finish(&h).await;
        sqlx::query("UPDATE one_program SET status = 'failed', last_error = $2 WHERE id = $1")
            .bind(&program)
            .bind(format!("gave up: plain-word {RESOURCE_SECRET}"))
            .execute(h.pool())
            .await
            .unwrap();
        f.forget_log_filters();
        let view = f.view(&stuck).await.unwrap();
        assert!(
            view["reason"]
                .as_str()
                .is_some_and(|r| r.starts_with("[reason withheld: ") && r.contains(budget)),
            "{view}"
        );
    }
}

/// The resources' part of a filter past its budget, and past its
/// deadline, withholds what it filters with a marker that names the part, and past the budget
/// the workspace's members are told, naming the resources. Control: the workspace's part, under its
/// budget, is not named.
#[tokio::test]
async fn the_resources_part_past_its_bounds_says_so() {
    with_a_longer_limit(the_resources_part_past).await;
}

/// The test above, with a deadline of `limit` seconds.
async fn the_resources_part_past(limit: u64) {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_secs(limit))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    let line = format!("plain-word {RESOURCE_SECRET}");
    let (began, release) = secrets.hold_next_resolve();
    let late = f.filtered(&["res_app"], "n4-late", false, &line).await;
    assert_eq!(
        late,
        format!(
            "[reason withheld: the secret values of the resources the run acts on were not read \
             and built into a filter within {limit} s]"
        )
    );
    began.notified().await;
    release.notify_one();
    for n in 0..600 {
        secrets.add_resource_secret(&format!("BIG_{n:03}"), &format!("big-value-{n:03}-k3v9q"));
    }
    let past = f.filtered(&["res_app"], "n4-past", false, &line).await;
    assert!(
        past.starts_with(
            "[reason withheld: the secret values of the resources the run acts on pass the \
             filter's budget (65536 bytes of patterns, or 1048576 patterns; "
        ),
        "{past}"
    );
    let told = withheld_notices(&h, f.workspace).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (&told[0]["part"], &told[0]["targets"]),
        (&json!("resources"), &json!(["res_app"])),
        "{told:?}"
    );
    assert!(!past.contains("of the workspace"), "control: {past}");
}

/// A resolver slower than the deadline. The workspace's page is held past it when a
/// step starts: the start's line is withheld with a marker that names the deadline, and the step
/// goes on (its first poll, in the same round, waits for the build too: the same marker, or its
/// lines kept once the build ended). The filter never waits for the page however long it takes.
/// Control: the build goes on and is kept once the page comes, so the run's later lines are kept,
/// redacted, with no marker, and the slow page is read once.
#[tokio::test]
async fn a_resolver_slower_than_the_deadline_withholds_the_lines_saying_so() {
    with_a_longer_limit(a_resolver_slower_than).await;
}

/// The test above, with a deadline of `limit` seconds.
async fn a_resolver_slower_than(limit: u64) {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(Budget::DEFAULT, Duration::from_secs(limit))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let pages = f.workspace_pages();
    let (began, release) = secrets.hold_next_page();
    // The page comes four seconds after the deadline, within the step's budget.
    tokio::spawn(async move {
        began.notified().await;
        tokio::time::sleep(Duration::from_secs(limit + 4)).await;
        release.notify_one();
    });
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let late = format!(
        "[log lines withheld: the secret values of the workspace were not read and built into a \
         filter within {limit} s]"
    );
    let started = lines(&f, &run).await;
    assert_eq!(
        started.first(),
        Some(&("on_app".to_owned(), late)),
        "{started:?}"
    );
    for _ in 0..600 {
        if f.workspace_pages() > pages {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    talk_through(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &run).await;
    let (first, later) = kept.split_at(started.len());
    assert_eq!(first, &started[..], "kept as they were");
    assert!(later.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in &kept {
        assert!(
            !line.contains(RESOURCE_SECRET) && !line.contains(TEAM_SECRET),
            "{step}: {line}"
        );
    }
    for (step, line) in later {
        assert!(
            line.contains("plain-word") && !line.contains("withheld"),
            "control: {step}: {line}"
        );
    }
    // One page of values, and one of the values retired since the run began (none here): one
    // build, which went on past the deadline and was kept.
    assert_eq!(
        f.workspace_pages() - pages,
        2,
        "control: read once, the slow page and the retired ones, then kept"
    );
}

/// The resources' part of a step's filter is built one at a time for a
/// key, and a build kept is never replaced by one that began before it. The resolver cannot tell
/// its generation. A first use reads `res_app`'s configuration and is held past the deadline; a
/// second use of the same key, not fresh, comes while it is held; a secret is then set on
/// `res_app`, and a third use, fresh (after a kind set it), comes too; then the first read is let
/// go. Were the second and third built on their own (three reads), the first, landing last,
/// would replace the third's filter with one that missed the new secret: a later use would keep
/// it in plain text. The second and third wait for the first: the second takes its build, the third
/// builds after it (two reads), and the later use hides the new secret. Control: each use while
/// the read is held is withheld or hides what it shows, never plain.
#[tokio::test]
async fn the_resources_part_is_built_once_at_a_time_and_kept_by_its_latest_build() {
    const SET_SINCE: &str = "set-since-the-first-read-5q8w";
    let Some((_h, f, _kinds)) =
        setup_with(|f| f.redact_limits(Budget::DEFAULT, Duration::from_secs(2))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    secrets.without_generation();
    let key = "s1-run:run-filter:[res_app]";
    let line = format!("old {RESOURCE_SECRET} new {SET_SINCE}");
    let (began, release) = secrets.hold_next_resolve();
    let first = f.filtered(&["res_app"], key, false, &line).await;
    began.notified().await;
    let second = f.filtered(&["res_app"], key, false, &line).await;
    secrets.add_resource_secret("SET_SINCE", SET_SINCE);
    let third = f.filtered(&["res_app"], key, true, &line).await;
    for (at, shown) in [("first", &first), ("second", &second), ("third", &third)] {
        assert!(
            !shown.contains(RESOURCE_SECRET),
            "control: the {at} use: {shown}"
        );
    }
    release.notify_one();
    for _ in 0..1_200 {
        if f.filter_builds_going() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(f.filter_builds_going(), 0, "every build ended");
    let later = f.filtered(&["res_app"], key, false, &line).await;
    assert_eq!(
        (secrets.resolves(), later.contains(SET_SINCE)),
        (2, false),
        "(the reads of the resource, the later use showing the secret set since): {later}"
    );
}

/// The workspace's current values are under the budget, and values retired since a
/// running run began take its build past it: retired values count, so the run's lines written
/// after are withheld with the budget's marker. Control: its lines before the retirements (the
/// start's and its first poll's) are kept, redacted, with no marker.
#[tokio::test]
async fn values_retired_while_a_run_goes_count_in_the_budget() {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_mins(1))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    let owner = f.owner_principal();
    let wf = f.save(&owner, &talking()).await.unwrap();
    let (run, _) = f
        .run(&owner, &wf, &json!({ "app": "res_app" }))
        .await
        .unwrap();
    finish(&h).await;
    let before = lines(&f, &run).await;
    assert!(!before.is_empty(), "control: {before:?}");
    for (step, line) in &before {
        assert!(
            step == "on_app" && line.contains("plain-word") && !line.contains("withheld"),
            "control: {before:?}"
        );
    }
    let now = h.clock().now();
    began_at(&h, &run, now - time::Duration::hours(1)).await;
    // Each takes about 220 bytes of patterns: 600 of them pass the 64 KiB budget twice over.
    for n in 0..600 {
        secrets.retire(
            &format!("OLD_{n:03}"),
            &format!("old-value-{n:03}-k3v9q"),
            now - time::Duration::minutes(30),
        );
    }
    talk_through(&h).await;
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    let kept = lines(&f, &run).await;
    let (old, new) = kept.split_at(before.len());
    assert_eq!(old, &before[..], "control: kept as they were");
    assert!(new.iter().any(|(step, _)| step == "free"), "{kept:?}");
    for (step, line) in new {
        assert!(past_budget(line), "{step}: {line}");
    }
}

/// A resource secret of 16 KiB with no repeats, whose patterns pass the bytes under which a
/// build never waits for room ([`ever_one_secrets_api::redact::SMALL_BUILD_BYTES`]).
fn large_secret() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..16_384)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let at = usize::try_from(x >> 33).unwrap_or(0) % ALPHABET.len();
            char::from(ALPHABET[at])
        })
        .collect()
}

/// Another workspace's builds take all the room of the process's
/// matcher builds that they may, and this workspace's filter is still built and used: its line
/// is kept, redacted, not withheld. Unshared, one workspace's builds could take all of it
/// (64 MiB), and every other workspace's build of 64 KiB of patterns or more would wait behind
/// them past its deadline, so its lines would be withheld. Control: what the other workspace holds
/// is at most its share, and the line's plain text is kept.
#[tokio::test]
async fn another_workspace_at_its_share_of_the_builds_never_holds_back_this_ones_filter() {
    let Some((_h, f, _kinds)) =
        setup_with(|f| f.redact_limits(Budget::DEFAULT, Duration::from_secs(5))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    let large = large_secret();
    secrets.add_resource_secret("LARGE", &large);
    let line = format!("one {RESOURCE_SECRET} two {large} three");
    let flood = ever_one_secrets_api::redact::occupy("ws_flood_r2s1", 1 << 20);
    let held = flood.bytes();
    let shown = f
        .filtered(
            &["res_app"],
            "r2s1-share:run-filter:[res_app]",
            false,
            &line,
        )
        .await;
    drop(flood);
    assert_eq!(
        (
            held <= ever_one_secrets_api::redact::SHARE_BYTES,
            shown.contains("withheld"),
            shown.contains(&large) || shown.contains(RESOURCE_SECRET),
        ),
        (true, false, false),
        "(the other workspace holds at most its share: {held} bytes, this one's filter withheld, \
         a secret shown): {shown}"
    );
    assert!(
        shown.starts_with("one ") && shown.ends_with(" three"),
        "control: {shown}"
    );
}

/// The resources' part of runs' filters is kept under their
/// workspace and resources, not under each run, so the runs on one resource share one build.
/// Ten runs an event started on `res_app`, listed with no filter kept, resolve its configuration
/// once, not once for each run: 30 runs on one resource would build it 30 times a minute.
/// Control: no run shows the secret, and the field's plain text is kept.
#[tokio::test]
async fn runs_on_the_same_resources_share_one_build_of_their_filter() {
    let Some((h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    pushed(&f);
    let owner = f.owner_principal();
    let wf = f
        .save(
            &owner,
            &json!({
                "schema": "ever-flow/v1", "name": "Pushed on the app",
                "triggers": [{ "kind": "test.pushed" }],
                "steps": { "on_app": { "kind": "talk", "on": { "resource": "res_app" } } }
            }),
        )
        .await
        .unwrap();
    let field = json!({ "app": format!("plain-word {RESOURCE_SECRET}") });
    let (run, _) = f.fire(&wf, "test.pushed", &field).await.unwrap();
    for _ in 0..6 {
        finish(&h).await;
        h.advance(Duration::from_secs(5));
    }
    assert_eq!(f.view(&run).await.unwrap()["status"], "succeeded");
    // Nine more runs as it ended (an id, and no dedupe key, of their own).
    sqlx::query(
        "INSERT INTO p_flows.runs
         SELECT (jsonb_populate_record(NULL::p_flows.runs,
                   to_jsonb(r) || jsonb_build_object('id', r.id || 'c' || g, 'dedupe_key', NULL))).*
           FROM p_flows.runs r, generate_series(1, 9) g WHERE r.id = $1",
    )
    .bind(&run)
    .execute(h.pool())
    .await
    .unwrap();
    f.forget_log_filters();
    let resolves = secrets.resolves();
    let listed = f.list(&wf).await.unwrap();
    assert_eq!(
        listed["runs"].as_array().map_or(0, Vec::len),
        10,
        "{listed}"
    );
    assert!(!listed.to_string().contains(RESOURCE_SECRET), "{listed}");
    assert!(
        listed["runs"][0]["trigger"]["fields"]["app"]
            .as_str()
            .is_some_and(|app| app.contains("plain-word")),
        "control: {listed}"
    );
    assert_eq!(
        secrets.resolves() - resolves,
        1,
        "the resource's configuration, resolved for ten runs"
    );
}

/// A part of a workspace's filters past its budget tells the
/// workspace once, when it goes past, not at each build that finds it still past. The
/// workspace's values pass the budget, and three builds, each after its generation moved, tell
/// it once, not once for each build. Control: once a build is within the budget and the next
/// is past it again, it is told again.
#[tokio::test]
async fn a_part_past_its_budget_is_told_once_until_it_changes() {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_mins(1))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    for _ in 0..3 {
        secrets.set(Secrets::Many);
        f.workspace_redactor().await.unwrap();
    }
    let told = withheld_notices(&h, f.workspace).await.len();
    secrets.set(Secrets::Reads);
    f.workspace_redactor().await.unwrap();
    secrets.set(Secrets::Many);
    f.workspace_redactor().await.unwrap();
    assert_eq!(
        (told, withheld_notices(&h, f.workspace).await.len()),
        (1, 2),
        "(told after three builds past the budget, then after one within it and one past again)"
    );
}

/// Two workspaces' filters are built each under its own
/// share of the process's matcher builds: the bytes of each one's resources part are counted
/// under its workspace, and so are those of its workspace part: a third workspace whose own
/// values pass the bytes under which a build never waits counts more than one whose values are
/// small, by at least those bytes. Without this test, filters built under one owner for every
/// workspace (or under none) would pass every test, and one workspace's builds could again take
/// the whole room. Control: each filter is built and used, its secret hidden.
#[tokio::test]
async fn two_workspaces_filters_are_built_each_under_its_own_share() {
    let Some((_h, f, _kinds)) = setup().await else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    secrets.add_resource_secret("LARGE", &large_secret());
    let other = WorkspaceId::new();
    let line = format!("one {RESOURCE_SECRET} three");
    let on = [Target::Resource("res_app".into())];
    let here = f
        .filtered_on(
            f.workspace,
            &on,
            "r3n3-owners:run-filter:[res_app]",
            false,
            &line,
        )
        .await;
    let there = f
        .filtered_on(
            other,
            &on,
            "r3n3-owners-other:run-filter:[res_app]",
            false,
            &line,
        )
        .await;
    let counted = |ws: WorkspaceId| ever_one_secrets_api::redact::admitted(&ws.to_string());
    let (mine, theirs) = (counted(f.workspace), counted(other));
    let small = ever_one_secrets_api::redact::SMALL_BUILD_BYTES;
    let own_values: String = large_secret().chars().rev().collect();
    secrets.create("LARGE_TEAM", &own_values);
    let third = WorkspaceId::new();
    let yonder = f
        .filtered_on(
            third,
            &on,
            "r4n2-owners-third:run-filter:[res_app]",
            false,
            &line,
        )
        .await;
    let both = counted(third);
    assert!(
        both >= theirs + small,
        "(bytes counted under a workspace with large values of its own: {both}, under one \
         without: {theirs})"
    );
    assert_eq!(
        (mine >= small, theirs >= small),
        (true, true),
        "(bytes counted under this workspace: {mine}, under the other: {theirs})"
    );
    for shown in [&here, &there, &yonder] {
        assert!(
            shown.starts_with("one ") && !shown.contains(RESOURCE_SECRET),
            "control: {shown}"
        );
    }
}

/// A resources part that found no room by its use's
/// deadline is not kept, and a use queued behind it whose deadline passed meanwhile reads
/// nothing; the next use reads and builds it. The workspace's share of the process's matcher
/// builds is held (`hold_share`, which takes no room from the tests beside it). A use's build is
/// held in the resolver past its deadline, and a second use's waits behind it past its own. Once
/// the first reads on, finds no room and gives up, the second reads nothing. With the share
/// given back, a third use builds the part and uses it. The second does not read every value
/// again for nobody. Controls: the first two uses are withheld at the deadline, and the third
/// shows the line, its secret hidden.
#[tokio::test]
async fn a_part_that_found_no_room_is_not_kept_and_a_use_that_left_reads_nothing() {
    let Some((_h, f, _kinds)) =
        setup_with(|f| f.redact_limits(Budget::DEFAULT, Duration::from_secs(2))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    secrets.without_generation();
    secrets.add_resource_secret("LARGE", &large_secret());
    let key = "r3n1-room:run-filter:[res_app]";
    let line = format!("one {RESOURCE_SECRET} three");
    let held = ever_one_secrets_api::redact::hold_share(&f.workspace.to_string());
    let (began, release) = secrets.hold_next_resolve();
    let first = f.filtered(&["res_app"], key, false, &line).await;
    began.notified().await;
    let second = f.filtered(&["res_app"], key, false, &line).await;
    release.notify_one();
    for _ in 0..1_200 {
        if f.filter_builds_going() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let read = secrets.resolves();
    drop(held);
    let third = f.filtered(&["res_app"], key, false, &line).await;
    assert_eq!(
        (read, third.contains("withheld"), secrets.resolves()),
        (1, false, 2),
        "(the reads by the first two uses, the third withheld, the reads after it): {third}"
    );
    for withheld in [&first, &second] {
        assert!(
            withheld.starts_with("[reason withheld: the secret values of the resources")
                && withheld.contains("within 2 s"),
            "control: {withheld}"
        );
    }
    assert!(
        third.starts_with("one ") && !third.contains(RESOURCE_SECRET),
        "control: {third}"
    );
}

/// A fresh use that left at its deadline while its task waited for
/// the key's build reads nothing, and the build kept under the key, read before it asked, is
/// forgotten, so the next use reads again and hides what was set since. The resolver cannot
/// tell its generation. A first use's read is held past the deadline; a secret is then set on
/// `res_app`, and a fresh use (after a kind set it) waits behind the read past its own deadline.
/// Once the first lands, the fresh use's task reads nothing, not every value again for nobody;
/// without the forgetting, the next use would take the first build and show the secret set since
/// in plain text. Controls: the first two uses are withheld at the
/// deadline, and the next shows the line, both secrets hidden.
#[tokio::test]
async fn a_fresh_use_that_left_reads_nothing_and_the_build_before_it_is_not_served() {
    const SET_SINCE: &str = "set-since-the-fresh-ask-r4n1";
    let Some((_h, f, _kinds)) =
        setup_with(|f| f.redact_limits(Budget::DEFAULT, Duration::from_secs(2))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    secrets.without_generation();
    let key = "r4n1-run:run-filter:[res_app]";
    let line = format!("old {RESOURCE_SECRET} new {SET_SINCE}");
    let (began, release) = secrets.hold_next_resolve();
    let first = f.filtered(&["res_app"], key, false, &line).await;
    began.notified().await;
    secrets.add_resource_secret("SET_SINCE", SET_SINCE);
    let fresh = f.filtered(&["res_app"], key, true, &line).await;
    release.notify_one();
    for _ in 0..1_200 {
        if f.filter_builds_going() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let read = secrets.resolves();
    let next = f.filtered(&["res_app"], key, false, &line).await;
    assert_eq!(
        (read, next.contains(SET_SINCE), secrets.resolves()),
        (1, false, 2),
        "(the reads by the first two uses, the next showing the secret set since, the reads \
         after it): {next}"
    );
    for (at, shown) in [("first", &first), ("fresh", &fresh)] {
        assert!(
            shown.starts_with("[reason withheld: the secret values of the resources")
                && shown.contains("within 2 s"),
            "control: the {at} use: {shown}"
        );
    }
    assert!(
        next.starts_with("old ") && !next.contains(RESOURCE_SECRET),
        "control: {next}"
    );
}

/// A resources part past its budget, built three times
/// (its values changed between), tells its workspace once, and the event names its resources
/// alone, sorted, however each run lists its targets (in another order, beside a node or an
/// environment). Were the told key every target's id in the order given, each listing would tell
/// again and name nodes and environments. Control: each use is withheld with the budget's
/// marker.
#[tokio::test]
async fn a_resources_part_past_its_budget_is_told_once_however_its_targets_are_listed() {
    let Some((h, f, _kinds)) =
        setup_with(|f| f.redact_limits(SMALL_BUDGET, Duration::from_mins(1))).await
    else {
        return;
    };
    let (_talker, secrets) = talkers(&f);
    secrets.add_resource_secret("LARGE", &large_secret());
    let key = "r3n2-told:run-filter:[\"res_app\"]";
    let line = format!("one {RESOURCE_SECRET} three");
    let app = || Target::Resource("res_app".into());
    let listings = [
        vec![app()],
        vec![Target::Node("node_r3n2".into()), app()],
        vec![app(), Target::Environment("env_r3n2".into()), app()],
    ];
    let mut shown = Vec::new();
    for (n, on) in listings.iter().enumerate() {
        secrets.add_resource_secret(&format!("MORE_{n}"), &format!("more-value-{n}-p4t8"));
        shown.push(f.filtered_on(f.workspace, on, key, false, &line).await);
    }
    let notices = withheld_notices(&h, f.workspace).await;
    let told: Vec<(&Value, &Value)> = notices
        .iter()
        .map(|notice| (&notice["part"], &notice["targets"]))
        .collect();
    assert_eq!(
        told,
        vec![(&json!("resources"), &json!(["res_app"]))],
        "the events: {notices:?}"
    );
    for line in &shown {
        assert!(
            line.starts_with("[reason withheld: the secret values of the resources")
                && line.contains("pass the filter's budget"),
            "control: {line}"
        );
    }
}
