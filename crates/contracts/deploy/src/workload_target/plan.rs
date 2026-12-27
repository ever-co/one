//! What a target reports ([`Observed`]) and what an apply would change ([`Plan`]): data, compared
//! per process by hash (spec 024 decision 2).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use super::Subject;
use crate::workload::{Process, Workload, canonical_json, sha256};

/// The hash of a process without its replica count: two processes with the same template differ
/// only in how many copies run, which a target changes in place.
#[must_use]
pub fn template_hash(process: &Process) -> String {
    let mut value = serde_json::to_value(process).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.remove("replicas");
    }
    sha256(&canonical_json(&value))
}

fn part_hash<T: Serialize>(part: &T) -> String {
    sha256(&canonical_json(
        &serde_json::to_value(part).unwrap_or(Value::Null),
    ))
}

/// What happens to one process, route or volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PlanAction {
    /// It does not exist yet.
    Create,
    /// It changes without a restart (a replica count).
    UpdateInPlace,
    /// It is replaced by a new one, rolling (the strategy is spec H10's; adapters execute it).
    Replace,
    /// It is removed.
    Delete,
    /// Nothing changes.
    Noop,
}

/// One line of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Change {
    /// The process, route or volume.
    pub name: String,
    /// What happens to it.
    pub action: PlanAction,
    /// Why, in words a person reads before approving.
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// A process's line of a plan.
pub type ProcessPlan = Change;

/// What applying a workload would change (decision 2). A plan carries the workload it was made
/// for, so [`super::WorkloadTarget::apply`] needs nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Plan {
    /// The workload this plan is for.
    pub subject: Subject,
    /// The workload to reach.
    pub desired: Workload,
    /// Its hash ([`Workload::hash`]).
    pub desired_hash: String,
    /// [`Observed::fingerprint`] of the observation the plan was made from. An apply reconciles
    /// the target to `desired` whatever it finds, so a plan made from an older observation is
    /// safe to apply; a caller that showed the plan to a person compares this with a fresh
    /// observation ([`Plan::is_based_on`]) to know whether what was approved is still what
    /// would happen.
    #[serde(default)]
    pub base: String,
    /// One line per process, desired or running.
    pub processes: Vec<ProcessPlan>,
    /// One line per route.
    #[serde(default)]
    pub routes: Vec<Change>,
    /// One line per volume.
    #[serde(default)]
    pub volumes: Vec<Change>,
    /// What a person should know before applying ("this will restart 3 processes").
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl Plan {
    /// The plan every adapter starts from: processes compared by hash (new → create, the same →
    /// no-op, only the replica count differs → update in place, anything else → replace, gone →
    /// delete), routes and volumes compared by hash, and a warning for every restart and every
    /// volume that would be detached. An adapter refines it where its target does better.
    #[must_use]
    pub fn diff(desired: &Workload, observed: &Observed) -> Self {
        let running: BTreeMap<&str, &ProcessObserved> = observed
            .processes
            .iter()
            .map(|p| (p.name.as_str(), p))
            .collect();
        let mut processes: Vec<Change> = desired
            .processes
            .iter()
            .map(|p| diff_process(p, running.get(p.name.as_str()).copied()))
            .collect();
        let wanted: BTreeSet<&str> = desired.processes.iter().map(|p| p.name.as_str()).collect();
        for gone in observed
            .processes
            .iter()
            .filter(|p| !wanted.contains(p.name.as_str()))
        {
            processes.push(Change {
                name: gone.name.clone(),
                action: PlanAction::Delete,
                reasons: vec!["no longer in the workload".to_owned()],
            });
        }

        let routes = diff_parts(
            desired
                .routes
                .iter()
                .map(|r| (r.name.as_str(), part_hash(r))),
            &observed.routes,
        );
        let volumes = diff_parts(
            desired
                .volumes
                .iter()
                .map(|v| (v.name.as_str(), part_hash(v))),
            &observed.volumes,
        );

        let mut warnings = Vec::new();
        let restarts = processes
            .iter()
            .filter(|c| c.action == PlanAction::Replace)
            .count();
        if restarts > 0 {
            warnings.push(format!("this will restart {restarts} process(es)"));
        }
        let stops = processes
            .iter()
            .filter(|c| c.action == PlanAction::Delete)
            .count();
        if stops > 0 {
            warnings.push(format!("this will stop {stops} process(es)"));
        }
        for volume in volumes.iter().filter(|c| c.action == PlanAction::Delete) {
            warnings.push(format!("this will detach volume `{}`", volume.name));
        }

        Self {
            subject: observed.subject.clone(),
            desired: desired.clone(),
            desired_hash: desired.hash(),
            base: observed.fingerprint(),
            processes,
            routes,
            volumes,
            warnings,
        }
    }

    /// Whether `observed` is still the state this plan was made from.
    #[must_use]
    pub fn is_based_on(&self, observed: &Observed) -> bool {
        self.base == observed.fingerprint()
    }

    /// Whether applying changes nothing.
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.lines().all(|c| c.action == PlanAction::Noop)
    }

    /// Whether applying restarts, stops or detaches something that runs: what a person is shown
    /// before a risky apply.
    #[must_use]
    pub fn is_disruptive(&self) -> bool {
        self.processes
            .iter()
            .any(|c| matches!(c.action, PlanAction::Replace | PlanAction::Delete))
            || self.volumes.iter().any(|c| c.action == PlanAction::Delete)
    }

    /// The line for one process.
    #[must_use]
    pub fn process(&self, name: &str) -> Option<&ProcessPlan> {
        self.processes.iter().find(|c| c.name == name)
    }

    /// Every line: processes, then routes, then volumes.
    pub fn lines(&self) -> impl Iterator<Item = &Change> {
        self.processes
            .iter()
            .chain(self.routes.iter())
            .chain(self.volumes.iter())
    }

    /// One sentence: how many lines of each action.
    #[must_use]
    pub fn summary(&self) -> String {
        let count = |action: PlanAction| self.lines().filter(|c| c.action == action).count();
        format!(
            "{} to create, {} to update in place, {} to replace, {} to delete, {} unchanged",
            count(PlanAction::Create),
            count(PlanAction::UpdateInPlace),
            count(PlanAction::Replace),
            count(PlanAction::Delete),
            count(PlanAction::Noop),
        )
    }
}

/// One process's line: new → create, the same → no-op, only the replica count differs → update
/// in place, anything else → replace.
fn diff_process(process: &Process, running: Option<&ProcessObserved>) -> Change {
    let line = |action, reasons| Change {
        name: process.name.clone(),
        action,
        reasons,
    };
    let Some(now) = running else {
        return line(
            PlanAction::Create,
            vec![format!(
                "new process, {} replica(s) of {}",
                process.replicas,
                process.image.reference()
            )],
        );
    };
    if now.spec_hash.as_deref() == Some(part_hash(process).as_str()) {
        return line(PlanAction::Noop, Vec::new());
    }
    let replicas = format!("replicas {} → {}", now.desired_replicas, process.replicas);
    if now.template_hash.as_deref() == Some(template_hash(process).as_str()) {
        return line(PlanAction::UpdateInPlace, vec![replicas]);
    }
    let mut reasons = Vec::new();
    if now.image_digest.as_deref() == Some(process.image.digest.as_str()) {
        reasons.push("the process definition changed".to_owned());
    } else {
        reasons.push(format!("image → {}", process.image.reference()));
    }
    if now.desired_replicas != process.replicas {
        reasons.push(replicas);
    }
    line(PlanAction::Replace, reasons)
}

fn diff_parts<'a>(
    desired: impl Iterator<Item = (&'a str, String)>,
    observed: &[PartObserved],
) -> Vec<Change> {
    let running: BTreeMap<&str, &PartObserved> =
        observed.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (name, hash) in desired {
        seen.insert(name.to_owned());
        let action = match running.get(name) {
            None => PlanAction::Create,
            Some(now) if now.hash.as_deref() == Some(hash.as_str()) => PlanAction::Noop,
            Some(_) => PlanAction::UpdateInPlace,
        };
        out.push(Change {
            name: name.to_owned(),
            action,
            reasons: Vec::new(),
        });
    }
    for gone in observed.iter().filter(|p| !seen.contains(&p.name)) {
        out.push(Change {
            name: gone.name.clone(),
            action: PlanAction::Delete,
            reasons: vec!["no longer in the workload".to_owned()],
        });
    }
    out
}

/// Whether `observed` holds exactly the parts `desired` names, each with the same definition.
fn parts_match<'a>(
    desired: impl Iterator<Item = (&'a str, String)>,
    observed: &[PartObserved],
) -> bool {
    let mut count = 0;
    for (name, hash) in desired {
        count += 1;
        if !observed
            .iter()
            .any(|p| p.name == name && p.hash.as_deref() == Some(hash.as_str()))
        {
            return false;
        }
    }
    count == observed.len()
}

/// What an apply did.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
pub struct Applied {
    /// The processes, routes and volumes it changed.
    #[serde(default)]
    pub changed: Vec<String>,
    /// The key had been applied before: nothing was done this time.
    #[serde(default)]
    pub replayed: bool,
}

/// Where a process stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessState {
    /// Accepted, nothing started yet.
    Pending,
    /// Starting, or rolling to a new definition.
    Starting,
    /// Every replica is up and ready.
    Running,
    /// Up, but not answering its readiness probe.
    NotReady,
    /// Restarting over and over (a crash loop).
    Degraded,
    /// Stopped.
    Stopped,
    /// The target cannot tell (also what a state a newer agent reports reads as).
    #[default]
    #[serde(other)]
    Unknown,
}

/// How a process last ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ExitInfo {
    /// The exit code.
    pub code: i32,
    /// The target's word for it (`error`, `oom-killed`, `completed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The condition a target puts on every process of a release it handed on to another system
/// and nothing observes running (spec 028 decision 29); see [`Observed::delivered`].
pub const DELIVERED: &str = "delivered";
/// The condition a target puts on every process of a release that waits for a person before
/// anything runs (spec 028 decision 28); see [`Observed::proposed`].
pub const PROPOSED: &str = "proposed";
/// The condition a target puts on a process whose rollout it ended itself (spec 026 decision 16:
/// a node agent's crash loop or a replica that cannot start), its reason the cause and its
/// message the evidence; see [`Observed::failed`].
pub const ROLLOUT_FAILED: &str = "rollout-failed";

/// One fact a target states about a process (`ready`, `crash-loop`, `image-pulled`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Condition {
    /// The condition's name.
    pub kind: String,
    /// Whether it holds.
    pub status: bool,
    /// A short machine-readable cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The cause in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The definition a process is being replaced from, while replicas of it still run (a rolling
/// replace in progress, or one whose new definition never became ready).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PreviousDefinition {
    /// The hash of that definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_hash: Option<String>,
    /// Its image digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// How many of its replicas are still up and ready.
    pub ready_replicas: u32,
}

/// One process, as the target sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProcessObserved {
    /// The process's name in the workload.
    pub name: String,
    /// The hash of the definition the target runs (the process's canonical JSON): what a plan
    /// compares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_hash: Option<String>,
    /// [`template_hash`] of that definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_hash: Option<String>,
    /// How many replicas the target was asked for.
    pub desired_replicas: u32,
    /// How many replicas **of the definition `spec_hash` names** are up and ready. Replicas of
    /// an earlier definition that still run during a replace are counted in `previous`, never
    /// here: a process is ready when its new definition is.
    pub ready_replicas: u32,
    /// The definition being replaced, while replicas of it still run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<PreviousDefinition>,
    /// The image digest of the definition `spec_hash` names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// Restarts since the definition was applied.
    #[serde(default)]
    pub restarts: u32,
    /// How it last ended, if it ever did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<ExitInfo>,
    /// Where it stands.
    #[serde(default)]
    pub state: ProcessState,
    /// What the target states about it.
    #[serde(default)]
    pub conditions: Vec<Condition>,
}

impl ProcessObserved {
    /// Whether every replica asked for is ready.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self.state, ProcessState::Running) && self.ready_replicas >= self.desired_replicas
    }

    /// Whether anything answers for the process: its definition, or the one it is replacing.
    #[must_use]
    pub fn is_serving(&self) -> bool {
        self.ready_replicas > 0 || self.previous.as_ref().is_some_and(|p| p.ready_replicas > 0)
    }

    /// One condition by name.
    #[must_use]
    pub fn condition(&self, kind: &str) -> Option<&Condition> {
        self.conditions.iter().find(|c| c.kind == kind)
    }
}

/// A route or a volume, as the target holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PartObserved {
    /// Its name in the workload.
    pub name: String,
    /// The hash of the definition the target holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

/// What runs on a target for one subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Observed {
    /// The workload observed.
    pub subject: Subject,
    /// Its processes; empty when nothing of the subject is on the target.
    #[serde(default)]
    pub processes: Vec<ProcessObserved>,
    /// Its routes.
    #[serde(default)]
    pub routes: Vec<PartObserved>,
    /// Its volumes.
    #[serde(default)]
    pub volumes: Vec<PartObserved>,
}

impl Observed {
    /// Nothing of `subject` is on the target.
    #[must_use]
    pub const fn absent(subject: Subject) -> Self {
        Self {
            subject,
            processes: Vec::new(),
            routes: Vec::new(),
            volumes: Vec::new(),
        }
    }

    /// Whether nothing of the subject is left: the orphan scan after a destroy.
    #[must_use]
    pub fn is_absent(&self) -> bool {
        self.processes.is_empty() && self.routes.is_empty() && self.volumes.is_empty()
    }

    /// One process by name.
    #[must_use]
    pub fn process(&self, name: &str) -> Option<&ProcessObserved> {
        self.processes.iter().find(|p| p.name == name)
    }

    /// Whether the target runs exactly `desired` and all of it is ready: every process of the
    /// workload is observed with the same definition and every replica of it ready, every route
    /// and volume is held as defined, and nothing else is left. This is what a rollout waits for
    /// before it reports `running`.
    #[must_use]
    pub fn converged(&self, desired: &Workload) -> bool {
        let hashes = desired.process_hashes();
        let processes = self.processes.len() == desired.processes.len()
            && desired.processes.iter().all(|p| {
                self.process(&p.name).is_some_and(|now| {
                    now.spec_hash.as_deref() == hashes.get(&p.name).map(String::as_str)
                        && now.desired_replicas == p.replicas
                        && now.is_ready()
                })
            });
        processes
            && parts_match(
                desired
                    .routes
                    .iter()
                    .map(|r| (r.name.as_str(), part_hash(r))),
                &self.routes,
            )
            && parts_match(
                desired
                    .volumes
                    .iter()
                    .map(|v| (v.name.as_str(), part_hash(v))),
                &self.volumes,
            )
    }

    /// How `desired` was delivered, when the target handed it on to another system and nothing
    /// observes it running (spec 028 decision 29: a merged change request on a `GitOps` target
    /// without an observer): every process of `desired` is seen with its definition, state
    /// `unknown` and the condition [`DELIVERED`]; its message says how (`merged <sha>`). A
    /// target that sees the processes run answers through [`Observed::converged`] instead.
    #[must_use]
    pub fn delivered(&self, desired: &Workload) -> Option<String> {
        if self
            .processes
            .iter()
            .any(|p| p.state != ProcessState::Unknown)
        {
            return None;
        }
        self.all_carry(desired, DELIVERED)
    }

    /// What `desired` waits for, when the target holds it for a person before anything runs (a
    /// change request to merge): every process of `desired` is seen with its definition and the
    /// condition [`PROPOSED`], whose message names it.
    #[must_use]
    pub fn proposed(&self, desired: &Workload) -> Option<String> {
        self.all_carry(desired, PROPOSED)
    }

    /// Why the target ended `desired`'s rollout itself, when it did (spec 026 decision 16): a
    /// process of `desired`, seen with its definition, carries the condition [`ROLLOUT_FAILED`].
    /// `` `<process>`: <cause>: <evidence> ``; the earlier definition keeps serving on the target.
    #[must_use]
    pub fn failed(&self, desired: &Workload) -> Option<String> {
        let hashes = desired.process_hashes();
        desired.processes.iter().find_map(|p| {
            let now = self.process(&p.name)?;
            if now.spec_hash.as_deref() != hashes.get(&p.name).map(String::as_str) {
                return None;
            }
            let held = now
                .conditions
                .iter()
                .find(|c| c.kind == ROLLOUT_FAILED && c.status)?;
            let cause = held.reason.as_deref().unwrap_or("failed");
            Some(match held.message.as_deref().filter(|m| !m.is_empty()) {
                Some(evidence) => format!("`{}`: {cause}: {evidence}", p.name),
                None => format!("`{}`: {cause}", p.name),
            })
        })
    }

    /// The message of condition `kind` when every process of `desired` carries it, seen with the
    /// same definition.
    fn all_carry(&self, desired: &Workload, kind: &str) -> Option<String> {
        let hashes = desired.process_hashes();
        let mut message = None;
        for p in &desired.processes {
            let now = self.process(&p.name)?;
            if now.spec_hash.as_deref() != hashes.get(&p.name).map(String::as_str) {
                return None;
            }
            let held = now.conditions.iter().find(|c| c.kind == kind && c.status)?;
            message.get_or_insert_with(|| held.message.clone().unwrap_or_default());
        }
        message
    }

    /// A hash of what this observation says the target holds (each process's definition and
    /// replica count, each route and volume): two observations with the same fingerprint lead to
    /// the same plan. Readiness, restarts and conditions are not part of it.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let part = |p: &PartObserved| serde_json::json!([p.name, p.hash]);
        let mut processes: Vec<Value> = self
            .processes
            .iter()
            .map(|p| serde_json::json!([p.name, p.spec_hash, p.desired_replicas]))
            .collect();
        processes.sort_by_key(Value::to_string);
        let mut routes: Vec<Value> = self.routes.iter().map(part).collect();
        routes.sort_by_key(Value::to_string);
        let mut volumes: Vec<Value> = self.volumes.iter().map(part).collect();
        volumes.sort_by_key(Value::to_string);
        sha256(&canonical_json(&serde_json::json!({
            "processes": processes,
            "routes": routes,
            "volumes": volumes,
        })))
    }

    /// The processes that restart over and over.
    #[must_use]
    pub fn degraded(&self) -> Vec<&ProcessObserved> {
        self.processes
            .iter()
            .filter(|p| p.state == ProcessState::Degraded)
            .collect()
    }
}
