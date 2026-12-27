//! The stand-ins `deploy`, `rollback` and `restart` carried out at a workload target (spec 082 /
//! H61).
//!
//! When the installation has an adapter for `fake` targets in the `WorkloadTargets` slot (the
//! in-memory target `deploy-fake` registers), these three steps also ask that target to hold what
//! they did, through the slot and never a plugin dependency, and a step is done only once the
//! target was observed holding it: applied is not running. A process that restarts over and over
//! (the target calls it degraded) fails the step, as it will not become ready; one that does not
//! answer its readiness probe keeps the step waiting, until its timeout. Without that adapter they
//! record their effect only, as before.
//!
//! Each workspace has one target ([`target_id`]), and each resource a step acts on is one workload
//! there ([`workload_subject`]): a process `app` whose image stands for the commit. `deploy`
//! applies its commit; `rollback` goes back to the definition before the latest, or removes the
//! workload when there is none; `restart` applies the latest again with a marker, so the process
//! is replaced (a restart of nothing fails). A cancel that reaches a running step puts back what
//! ran before it, or removes the workload. Every call is idempotent by the step's key (and
//! `<key>:cancel` for a cancel), and a start repeated after a crash asks for the same again, within
//! the process: what each key asked is kept in memory, as the fake target keeps what it holds.
//!
//! A script can make the process a deploy asks for behave as the conformance image contract says
//! (`crash-loop`, `probe-fails`), so a test sees a process that never becomes ready.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::{Workload, sha256};
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, ProcessState, Subject, TargetCx, TargetError, TargetKind, TargetRow,
    WorkloadTarget, WorkloadTargets, conformance,
};
use ever_one_flow_api::{StepFault, StepInput, Target};
use serde_json::{Value, json};

/// The project and environment a stand-in workload is filed under: a step knows its resource only.
const PROJECT: &str = "prj_flow-steps-fake";
const ENVIRONMENT: &str = "env_flow-steps-fake";
/// The variable a restart changes, so the process is replaced.
const RESTART_ENV: &str = "EVER_FLOW_RESTART";

/// The id of the `fake` target a workspace's stand-in steps act at.
#[must_use]
pub fn target_id(workspace: WorkspaceId) -> String {
    format!("tgt_flow-steps-fake_{workspace}")
}

/// The workload a stand-in step on `resource` acts on at its workspace's target.
#[must_use]
pub fn workload_subject(workspace: WorkspaceId, resource: &str) -> Subject {
    Subject::new(workspace, PROJECT, ENVIRONMENT, resource)
}

/// What a step asked the target for.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "one order per fake step, held briefly; boxing the workload buys nothing here"
)]
enum Order {
    /// Hold this definition.
    Hold(Workload),
    /// Remove the workload.
    Remove,
}

/// One step carried out at the target.
#[derive(Debug, Clone)]
struct Asked {
    subject: Subject,
    order: Order,
    /// The definitions the workload had been given before the step: what a cancel puts back.
    before: Vec<Workload>,
}

/// A workload's place in the [`Book`]: its workspace and resource (resource ids repeat across
/// workspaces in tests).
fn slot(subject: &Subject) -> String {
    format!("{}/{}", subject.workspace, subject.key())
}

#[derive(Debug, Default)]
struct Book {
    /// The definitions each workload was given, oldest first, by [`slot`].
    history: BTreeMap<String, Vec<Workload>>,
    /// What each key asked, so the same key asks the same again.
    asked: BTreeMap<String, Asked>,
}

/// What the stand-ins asked their targets for. Cloning shares it, as [`crate::Fake`] shares its
/// effects.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ledger(Arc<Mutex<Book>>);

impl Ledger {
    fn lock(&self) -> MutexGuard<'_, Book> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The definition a deploy of `commit` gives: one process whose image stands for the commit, and
/// which behaves as `behavior` says (healthy when absent).
fn definition(commit: &str, behavior: Option<&str>) -> Option<Workload> {
    let mut process = json!({
        "name": "app",
        "image": { "registry": "registry.example.com", "repository": "flow-steps-fake", "digest": sha256(commit) },
    });
    if let Some(behavior) = behavior {
        process["env"] = json!([{ "name": conformance::BEHAVIOR_ENV, "value": behavior }]);
    }
    serde_json::from_value(json!({ "processes": [process] })).ok()
}

/// What the target was seen doing with what a step asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seen {
    /// It holds it: the definition runs and is ready, or the workload is gone.
    Holds,
    /// Not yet: a process still starts, or does not answer its probe.
    NotYet,
    /// Never: a process restarts over and over (why).
    Never(String),
}

/// `latest` with the marker of the restart `key`.
fn restarted(latest: &Workload, key: &str) -> Option<Workload> {
    let mut text = serde_json::to_value(latest).ok()?;
    let env = text.pointer_mut("/processes/0/env")?.as_array_mut()?;
    env.retain(|var| var["name"] != RESTART_ENV);
    env.push(json!({ "name": RESTART_ENV, "value": key }));
    serde_json::from_value(text).ok()
}

fn fault(e: &TargetError) -> StepFault {
    let message = format!("the workload target: {e}");
    if e.may_pass() {
        StepFault::Transient(message)
    } else {
        StepFault::Permanent(message)
    }
}

/// The stand-ins' way to a workload target.
#[derive(Clone)]
pub(crate) struct AtTarget {
    targets: Option<WorkloadTargets>,
    ledger: Ledger,
}

impl AtTarget {
    pub(crate) const fn new(targets: Option<WorkloadTargets>, ledger: Ledger) -> Self {
        Self { targets, ledger }
    }

    fn adapter(&self) -> Option<Arc<dyn WorkloadTarget>> {
        self.targets.as_ref()?.get(TargetKind::Fake)
    }

    /// What `kind` asks for under `input.key` (what it asked before, when it did).
    fn ask(
        &self,
        kind: &str,
        subject: &Subject,
        input: &StepInput,
        behavior: Option<&str>,
    ) -> Result<Asked, StepFault> {
        let mut book = self.ledger.lock();
        if let Some(asked) = book.asked.get(&input.key) {
            return Ok(asked.clone());
        }
        let history = book.history.entry(slot(subject)).or_default();
        let before = history.clone();
        let order = match kind {
            "deploy" => {
                let commit = input.with.get("commit").and_then(Value::as_str);
                let desired = definition(commit.unwrap_or("latest"), behavior)
                    .ok_or_else(|| StepFault::Permanent("no definition for the commit".into()))?;
                history.push(desired.clone());
                Order::Hold(desired)
            }
            "restart" => {
                let latest = history.last().ok_or_else(|| {
                    StepFault::Permanent(format!(
                        "nothing runs for {} at the workload target",
                        subject.resource
                    ))
                })?;
                Order::Hold(
                    restarted(latest, &input.key)
                        .ok_or_else(|| StepFault::Permanent("no definition to restart".into()))?,
                )
            }
            _ => {
                history.pop();
                history.last().cloned().map_or(Order::Remove, Order::Hold)
            }
        };
        let asked = Asked {
            subject: subject.clone(),
            order,
            before,
        };
        book.asked.insert(input.key.clone(), asked.clone());
        Ok(asked)
    }

    /// Carries a step of `kind` out at the target (a deploy's process behaving as `behavior`
    /// says): what the target was seen doing with it, or `None` when the step is not carried out
    /// at one.
    pub(crate) async fn carry_out(
        &self,
        kind: &str,
        workspace: WorkspaceId,
        input: &StepInput,
        behavior: Option<&str>,
    ) -> Result<Option<Seen>, StepFault> {
        let Some(adapter) = self.adapter() else {
            return Ok(None);
        };
        let (true, Some(Target::Resource(resource))) =
            (matches!(kind, "deploy" | "rollback" | "restart"), &input.on)
        else {
            return Ok(None);
        };
        let asked = self.ask(
            kind,
            &workload_subject(workspace, resource),
            input,
            behavior,
        )?;
        let row = row(workspace);
        send(&*adapter, &row, &asked.subject, &asked.order, &input.key)
            .await
            .map_err(|e| fault(&e))?;
        holds(&*adapter, &row, &asked).await.map(Some)
    }

    /// What the target does with what `key` asked: `None` when `key` was not carried out at one.
    pub(crate) async fn holds(&self, key: &str) -> Result<Option<Seen>, StepFault> {
        let asked = self.ledger.lock().asked.get(key).cloned();
        let (Some(adapter), Some(asked)) = (self.adapter(), asked) else {
            return Ok(None);
        };
        holds(&*adapter, &row(asked.subject.workspace), &asked)
            .await
            .map(Some)
    }

    /// Puts back what ran before `key`'s step, which a cancel reached while it ran.
    pub(crate) async fn undo(&self, key: &str) -> Result<(), StepFault> {
        let cancel = format!("{key}:cancel");
        let asked = {
            let mut book = self.ledger.lock();
            if let Some(undo) = book.asked.get(&cancel) {
                undo.clone()
            } else {
                let Some(step) = book.asked.get(key).cloned() else {
                    return Ok(());
                };
                let undo = Asked {
                    order: step
                        .before
                        .last()
                        .cloned()
                        .map_or(Order::Remove, Order::Hold),
                    subject: step.subject,
                    before: step.before,
                };
                book.history
                    .insert(slot(&undo.subject), undo.before.clone());
                book.asked.insert(cancel.clone(), undo.clone());
                undo
            }
        };
        let Some(adapter) = self.adapter() else {
            return Ok(());
        };
        send(
            &*adapter,
            &row(asked.subject.workspace),
            &asked.subject,
            &asked.order,
            &cancel,
        )
        .await
        .map_err(|e| fault(&e))
    }
}

/// The workspace's target, as the adapter reads it (no settings: the adapter's defaults).
fn row(workspace: WorkspaceId) -> TargetRow {
    let mut row = TargetRow::new(target_id(workspace), TargetKind::Fake, "flow-steps-fake");
    row.workspace = Some(workspace);
    row
}

async fn send(
    adapter: &dyn WorkloadTarget,
    row: &TargetRow,
    subject: &Subject,
    order: &Order,
    key: &str,
) -> Result<(), TargetError> {
    let cx = TargetCx::new();
    let key = IdempotencyKey::derived(key);
    match order {
        Order::Hold(desired) => {
            let observed = adapter.observe(&cx, row, subject).await?;
            let plan = adapter.plan(&cx, row, desired, &observed).await?;
            adapter.apply(&cx, row, &plan, key).await.map(|_| ())
        }
        Order::Remove => adapter.destroy(&cx, row, subject, key).await,
    }
}

async fn holds(
    adapter: &dyn WorkloadTarget,
    row: &TargetRow,
    asked: &Asked,
) -> Result<Seen, StepFault> {
    let observed = adapter
        .observe(&TargetCx::new(), row, &asked.subject)
        .await
        .map_err(|e| fault(&e))?;
    Ok(match &asked.order {
        Order::Hold(desired) if observed.converged(desired) => Seen::Holds,
        Order::Hold(desired) => desired
            .processes
            .iter()
            .filter_map(|p| observed.process(&p.name))
            .find(|p| p.state == ProcessState::Degraded)
            .map_or(Seen::NotYet, |p| {
                Seen::Never(format!(
                    "the process `{}` does not become ready at the workload target: it restarts \
                     over and over ({} restarts)",
                    p.name, p.restarts
                ))
            }),
        Order::Remove if observed.is_absent() => Seen::Holds,
        Order::Remove => Seen::NotYet,
    })
}
