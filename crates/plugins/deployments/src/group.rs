//! Group deploys (spec 031 / H10 decision 6): `deployments.deploy_environment` deploys the
//! resources of an environment in the order their `depends_on` names. When none of them declares
//! `depends_on`, the order comes from the `refs` between them: a
//! resource whose variables name another's output deploys after it. A cycle of such references
//! deploys in parallel and the answer names it. The program
//! `deployments.group` starts the pipelines in waves: a wave is every resource whose dependencies
//! all ended `ready` (or found nothing to deploy), at most the environment's concurrency; the
//! next wave starts when the wave has ended. A resource whose dependency failed is not deployed.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{DeployOptions, DeploySource, DeployTrigger};
use ever_one_programs::{Flow, OnConflict, Program, Spec, Status, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Deps;

/// One resource of a group deploy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GroupNode {
    /// `res_…`.
    pub resource: String,
    /// Its name in the environment (what `depends_on` names).
    pub name: String,
    /// The nodes it waits for (indices).
    pub after: Vec<usize>,
    /// Its deployment, once started.
    #[serde(default)]
    pub deployment: Option<String>,
    /// Its pipeline's program, once started.
    #[serde(default)]
    pub program: Option<String>,
    /// How it ended: `ready`, `skipped` (nothing to deploy), `error`, `canceled`, `superseded`,
    /// or `blocked` (a dependency did not end ready).
    #[serde(default)]
    pub outcome: Option<String>,
    /// Why it could not start, in words for a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl GroupNode {
    /// Whether its dependents may start.
    fn satisfied(&self) -> bool {
        matches!(self.outcome.as_deref(), Some("ready" | "skipped"))
    }

    fn started(&self) -> bool {
        self.program.is_some()
    }
}

/// What the group program carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GroupState {
    pub workspace: WorkspaceId,
    /// `env_…`.
    pub environment: String,
    pub nodes: Vec<GroupNode>,
    /// Pipelines at once.
    pub concurrency: u32,
    pub trigger: DeployTrigger,
    #[serde(default)]
    pub trigger_detail: Value,
    #[serde(default)]
    pub actor: Option<AccountId>,
    #[serde(default)]
    pub options: DeployOptions,
    /// What the order came from: `depends_on`, or `refs` when no resource declares one.
    #[serde(default = "declared")]
    pub ordered_by: String,
    /// `refs` only: resources whose references form a cycle, deployed in parallel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycles: Vec<Vec<String>>,
}

fn declared() -> String {
    "depends_on".to_owned()
}

/// One resource a group may deploy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Member {
    /// `res_…`.
    pub id: String,
    pub name: String,
    /// The names its `depends_on` lists.
    pub depends_on: Vec<String>,
}

/// A group's order.
#[derive(Debug)]
pub(crate) struct Planned {
    pub nodes: Vec<GroupNode>,
    /// `depends_on` or `refs`.
    pub ordered_by: &'static str,
    /// `refs` only: the names in each cycle of references, deployed in parallel.
    pub cycles: Vec<Vec<String>>,
}

/// The resources a spec's `refs` name (`"DATABASE_URL": "db.url"` names `db`), at any depth:
/// the resource's own, each process's and each job's.
pub(crate) fn references(spec: &Value) -> BTreeSet<String> {
    fn walk(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::Object(map) => {
                for (key, value) in map {
                    if key == "refs"
                        && let Some(refs) = value.as_object()
                    {
                        out.extend(
                            refs.values()
                                .filter_map(Value::as_str)
                                .filter_map(|r| r.split_once('.'))
                                .map(|(resource, _)| resource.to_owned()),
                        );
                    } else {
                        walk(value, out);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|i| walk(i, out)),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    walk(spec, &mut out);
    out
}

/// The resources a group deploys, in their order. When any of them declares `depends_on`, that
/// is the order: it names another resource of the group by name (a name outside the group is not
/// waited for), and a cycle is refused. When none does, a resource waits for every resource of
/// the group its `refs` reach, directly or through resources outside the group (`refs` holds
/// what each resource of the environment references, by name); a cycle of references is
/// deployed in parallel and reported in [`Planned::cycles`].
///
/// # Errors
/// The resources' `depends_on` form a cycle (in words, naming one resource of it).
pub(crate) fn plan(
    members: &[Member],
    refs: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Planned, String> {
    let index: BTreeMap<&str, usize> = members
        .iter()
        .enumerate()
        .map(|(i, m)| (m.name.as_str(), i))
        .collect();
    let by_depends_on = members.iter().any(|m| !m.depends_on.is_empty());
    let edges: Vec<Vec<usize>> = members
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut after: Vec<usize> = if by_depends_on {
                m.depends_on
                    .iter()
                    .filter_map(|d| index.get(d.as_str()).copied())
                    .collect()
            } else {
                reached(&m.name, &index, refs)
            };
            after.retain(|&j| j != i);
            after.sort_unstable();
            after.dedup();
            after
        })
        .collect();
    let (edges, cycles) = if by_depends_on {
        (edges, Vec::new())
    } else {
        parallel_cycles(edges, members)
    };
    let nodes: Vec<GroupNode> = members
        .iter()
        .zip(edges)
        .map(|(m, after)| GroupNode {
            resource: m.id.clone(),
            name: m.name.clone(),
            after,
            deployment: None,
            program: None,
            outcome: None,
            reason: None,
        })
        .collect();
    // Kahn's order: every node must be reachable from the roots.
    let mut left: Vec<usize> = nodes.iter().map(|n| n.after.len()).collect();
    let mut ready: Vec<usize> = (0..nodes.len()).filter(|&i| left[i] == 0).collect();
    let mut seen = 0;
    while let Some(i) = ready.pop() {
        seen += 1;
        for (j, n) in nodes.iter().enumerate() {
            if n.after.contains(&i) {
                left[j] -= 1;
                if left[j] == 0 {
                    ready.push(j);
                }
            }
        }
    }
    if seen < nodes.len() {
        let stuck = (0..nodes.len()).find(|&i| left[i] > 0).unwrap_or_default();
        return Err(format!(
            "dependency-cycle: `{}` depends on itself through `depends_on`",
            nodes[stuck].name
        ));
    }
    Ok(Planned {
        nodes,
        ordered_by: if by_depends_on { "depends_on" } else { "refs" },
        cycles,
    })
}

/// The members of the group that `name`'s references reach: a member ends the path, a resource
/// outside the group is followed through its own references.
fn reached(
    name: &str,
    index: &BTreeMap<&str, usize>,
    refs: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<usize> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::from([name]);
    let mut next: Vec<&str> = refs
        .get(name)
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect();
    while let Some(n) = next.pop() {
        if !seen.insert(n) {
            continue;
        }
        if let Some(&j) = index.get(n) {
            out.push(j);
        } else {
            next.extend(refs.get(n).into_iter().flatten().map(String::as_str));
        }
    }
    out
}

/// Deploys each cycle (a strongly connected component of more than one member) in parallel: its
/// members wait for what any of them references outside it, and not for each other. Returns the
/// edges that leaves and each cycle's names, sorted.
fn parallel_cycles(
    mut edges: Vec<Vec<usize>>,
    members: &[Member],
) -> (Vec<Vec<usize>>, Vec<Vec<String>>) {
    let component = components(&edges);
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, &c) in component.iter().enumerate() {
        groups.entry(c).or_default().push(i);
    }
    let mut cycles = Vec::new();
    for group in groups.into_values().filter(|g| g.len() > 1) {
        let mut outside: Vec<usize> = group
            .iter()
            .flat_map(|&i| edges[i].iter().copied())
            .filter(|&j| component[j] != component[group[0]])
            .collect();
        outside.sort_unstable();
        outside.dedup();
        // Groups are disjoint: this changes only this group's members' edges.
        for &i in &group {
            edges[i].clone_from(&outside);
        }
        let mut names: Vec<String> = group.iter().map(|&i| members[i].name.clone()).collect();
        names.sort();
        cycles.push(names);
    }
    cycles.sort();
    (edges, cycles)
}

/// Each node's strongly connected component (Tarjan's algorithm, iterative), as a number.
fn components(edges: &[Vec<usize>]) -> Vec<usize> {
    const NONE: usize = usize::MAX;
    let n = edges.len();
    let (mut index, mut low, mut component) = (vec![NONE; n], vec![0; n], vec![NONE; n]);
    let (mut on_stack, mut stack) = (vec![false; n], Vec::new());
    let (mut counter, mut found) = (0, 0);
    for root in 0..n {
        if index[root] != NONE {
            continue;
        }
        // (node, how many of its edges were visited)
        let mut calls = vec![(root, 0)];
        while let Some(&mut (v, ref mut next)) = calls.last_mut() {
            if *next == 0 {
                index[v] = counter;
                low[v] = counter;
                counter += 1;
                stack.push(v);
                on_stack[v] = true;
            }
            if let Some(&w) = edges[v].get(*next) {
                *next += 1;
                if index[w] == NONE {
                    calls.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            calls.pop();
            if let Some(&(parent, _)) = calls.last() {
                low[parent] = low[parent].min(low[v]);
            }
            if low[v] == index[v] {
                while let Some(w) = stack.pop() {
                    on_stack[w] = false;
                    component[w] = found;
                    if w == v {
                        break;
                    }
                }
                found += 1;
            }
        }
    }
    component
}

/// Marks every node a dependency of which ended without being satisfied, until nothing changes.
fn block(nodes: &mut [GroupNode]) {
    loop {
        let mut changed = false;
        for i in 0..nodes.len() {
            if nodes[i].started() || nodes[i].outcome.is_some() {
                continue;
            }
            let failed = nodes[i]
                .after
                .iter()
                .find(|&&j| nodes[j].outcome.is_some() && !nodes[j].satisfied())
                .copied();
            if failed.is_some() {
                nodes[i].outcome = Some("blocked".into());
                changed = true;
            }
        }
        if !changed {
            return;
        }
    }
}

/// The nodes that may start now: not started, every dependency satisfied; at most `limit`.
pub(crate) fn next_wave(nodes: &mut [GroupNode], limit: u32) -> Vec<usize> {
    block(nodes);
    (0..nodes.len())
        .filter(|&i| {
            !nodes[i].started()
                && nodes[i].outcome.is_none()
                && nodes[i].after.iter().all(|&j| nodes[j].satisfied())
        })
        .take(limit.max(1) as usize)
        .collect()
}

/// How a pipeline's program ended, as a group reads it.
fn outcome_of(status: Status, outcome: Option<&Value>) -> &'static str {
    let flag = |k: &str| outcome.and_then(|o| o.get(k)).and_then(Value::as_bool) == Some(true);
    match status {
        Status::Succeeded if flag("failed") => "error",
        Status::Succeeded if flag("canceled") => "canceled",
        Status::Succeeded if flag("superseded") => "superseded",
        Status::Succeeded if flag("rolled_back") => "rolled_back",
        Status::Succeeded if flag("skipped") => "skipped",
        Status::Succeeded => "ready",
        Status::Canceled => "canceled",
        _ => "error",
    }
}

/// The group program.
pub(crate) struct Group(pub(crate) Deps);

#[async_trait]
impl Program for Group {
    const KIND: &'static str = "deployments.group";
    type State = GroupState;

    fn spec(&self) -> Spec {
        Spec {
            start: "wave",
            group: Some("environment-deploy"),
            on_conflict: OnConflict::Queue,
            hard_deadline: Some(Duration::from_hours(12)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut GroupState) -> StepResult {
        if cx.label() != "wave" {
            return Err(StepError::permanent(format!(
                "deployments.group has no step `{}`",
                cx.label()
            )));
        }
        // What the last wave did.
        if state
            .nodes
            .iter()
            .any(|n| n.started() && n.outcome.is_none())
        {
            let children = cx.children().await?;
            for node in state
                .nodes
                .iter_mut()
                .filter(|n| n.started() && n.outcome.is_none())
            {
                let program = node.program.as_deref().unwrap_or_default();
                if let Some(c) = children.iter().find(|c| c.id.as_str() == program) {
                    match c.status {
                        Status::Running | Status::Waiting => {}
                        s => node.outcome = Some(outcome_of(s, c.outcome.as_ref()).to_owned()),
                    }
                }
            }
            if state
                .nodes
                .iter()
                .any(|n| n.started() && n.outcome.is_none())
            {
                return Ok(Flow::WaitChildren);
            }
        }
        let wave = next_wave(&mut state.nodes, state.concurrency);
        if wave.is_empty() {
            let summary: Vec<Value> = state
                .nodes
                .iter()
                .map(|n| {
                    json!({ "resource": n.resource, "name": n.name,
                                 "deployment": n.deployment, "outcome": n.outcome,
                                 "reason": n.reason })
                })
                .collect();
            return Flow::done(&json!({ "environment": state.environment, "resources": summary }));
        }
        for i in wave {
            let node = &state.nodes[i];
            let order = ever_one_deploy_api::pipeline::DeployOrder {
                workspace: state.workspace,
                resource: node.resource.clone(),
                trigger: state.trigger,
                trigger_detail: json!({ "group": cx.id().to_string(), "detail": state.trigger_detail }),
                source: DeploySource::Head,
                actor: state.actor,
                options: state.options.clone(),
                key: Some(format!("group:{}:{}", cx.id(), node.resource)),
            };
            match crate::pipelines::start_in_step(&self.0, cx, order).await {
                Ok(started) => {
                    let node = &mut state.nodes[i];
                    node.deployment = Some(started.deployment);
                    node.program = Some(started.program);
                }
                // A resource that can no longer deploy (deleted, unplaced, a full queue) ends here.
                Err(StepError::Permanent(why)) => {
                    state.nodes[i].outcome = Some("error".into());
                    state.nodes[i].reason = Some(why.chars().take(500).collect());
                    tracing::warn!(resource = %state.nodes[i].resource, error = %why,
                        "deployments: a group deploy could not start a pipeline");
                }
                Err(e) => return Err(e),
            }
        }
        if state
            .nodes
            .iter()
            .any(|n| n.started() && n.outcome.is_none())
        {
            Ok(Flow::WaitChildren)
        } else {
            Ok(Flow::next("wave"))
        }
    }
}

/// The dependency levels of a plan, by name: what a group deploys first, then next.
pub(crate) fn waves(nodes: &[GroupNode]) -> Vec<Vec<String>> {
    let mut level: Vec<Option<usize>> = vec![None; nodes.len()];
    let mut out: Vec<Vec<String>> = Vec::new();
    while level.iter().any(Option::is_none) {
        let next: Vec<usize> = (0..nodes.len())
            .filter(|&i| {
                level[i].is_none()
                    && nodes[i]
                        .after
                        .iter()
                        .all(|&j| level[j].is_some_and(|l| l < out.len()))
            })
            .collect();
        if next.is_empty() {
            break;
        }
        for &i in &next {
            level[i] = Some(out.len());
        }
        out.push(next.iter().map(|&i| nodes[i].name.clone()).collect());
    }
    out
}

/// Kinds that deploy a release through the pipeline.
const DEPLOYED_KINDS: [&str; 3] = ["app", "static", "stack"];

/// The input of `deployments.deploy_environment` (decision 6).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeployEnvironment {
    /// `env_…`.
    #[serde(default)]
    pub environment: String,
    /// Only these resources (`res_…`) of the environment; every placed one when absent.
    #[serde(default)]
    pub resources: Option<Vec<String>>,
    #[serde(default)]
    pub outside_window: bool,
    #[serde(default)]
    pub note: Option<String>,
}

/// What a group deploy of an environment takes.
struct Chosen {
    /// Every placed resource that deploys a release, or the ones asked for.
    members: Vec<Member>,
    /// What every resource of the environment references through `refs`, by name.
    refs: BTreeMap<String, BTreeSet<String>>,
}

/// The resources a group deploy of `environment` takes, with what each `depends_on` names: every
/// placed one that deploys a release, or the ones `wanted` names (each must be such a one).
async fn chosen(
    deps: &Deps,
    actor: &crate::Actor,
    environment: &str,
    wanted: Option<&[String]>,
) -> Result<Chosen, OneError> {
    let listed = deps
        .catalog
        .resources(
            actor.workspace,
            ever_one_resources_api::slots::CatalogScope::Environment(environment.to_owned()),
        )
        .await?;
    if let Some(wanted) = wanted
        && let Some(missing) = wanted.iter().find(|w| !listed.iter().any(|r| &r.id == *w))
    {
        return Err(OneError::not_found(format!("resource {missing}")));
    }
    let refs: BTreeMap<String, BTreeSet<String>> = listed
        .iter()
        .map(|r| (r.name.clone(), references(&r.spec)))
        .collect();
    let mut chosen = Vec::new();
    for r in listed {
        if wanted.is_some_and(|w| !w.contains(&r.id)) {
            continue;
        }
        let placed = deps
            .specs
            .get(&r.id)
            .await?
            .is_some_and(|s| s.placement.is_some() && !s.deleted);
        if !DEPLOYED_KINDS.contains(&r.kind.as_str()) || !placed {
            if wanted.is_some() {
                return Err(OneError::conflict(format!(
                    "not-deployable: `{}` is not a placed resource that deploys a release",
                    r.name
                )));
            }
            continue;
        }
        let depends_on: Vec<String> = r
            .spec
            .get("depends_on")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        chosen.push(Member {
            id: r.id,
            name: r.name,
            depends_on,
        });
    }
    if chosen.is_empty() {
        return Err(OneError::conflict(
            "nothing-to-deploy: the environment has no placed resource that deploys a release",
        ));
    }
    Ok(Chosen {
        members: chosen,
        refs,
    })
}

/// Starts a group deploy of an environment: every placed resource that deploys a release (or
/// the ones named), in `depends_on` order, or in the order of their `refs` when none declares
/// one. Each pipeline deploys its resource's head; one that finds nothing new ends `skipped` and
/// its dependents go on.
pub(crate) async fn deploy_environment(
    deps: &Deps,
    actor: &crate::Actor,
    input: DeployEnvironment,
) -> Result<Value, OneError> {
    let Some(programs) = &deps.programs else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    let env = deps
        .catalog
        .environment(actor.workspace, &input.environment)
        .await?
        .ok_or_else(|| OneError::not_found("environment"))?;
    if input.note.as_ref().is_some_and(|n| n.chars().count() > 500) {
        return Err(OneError::invalid("a note is at most 500 characters"));
    }
    let chosen = chosen(deps, actor, &env.id, input.resources.as_deref()).await?;
    let Planned {
        nodes,
        ordered_by,
        cycles,
    } = plan(&chosen.members, &chosen.refs).map_err(OneError::invalid)?;
    let trigger = crate::pipelines::asked_by(&actor.principal);
    let now = time::OffsetDateTime::now_utc();
    if !env.deploy.open_at(now) && !input.outside_window {
        return Err(OneError::conflict(format!(
            "outside-window: `{}` deploys inside its windows; deploy with `outside_window` to go ahead now",
            env.name
        )));
    }
    let order = waves(&nodes);
    let state = GroupState {
        workspace: actor.workspace,
        environment: env.id.clone(),
        nodes,
        concurrency: env.deploy.concurrency(),
        trigger,
        trigger_detail: json!({ "actor": actor.principal.account() }),
        actor: actor.principal.account(),
        options: DeployOptions {
            outside_window: input.outside_window,
            note: input.note,
            ..DeployOptions::default()
        },
        ordered_by: ordered_by.to_owned(),
        cycles: cycles.clone(),
    };
    let mut tx = deps.pool.begin().await.map_err(crate::store::pg)?;
    let started = programs
        .start::<Group>(
            &mut tx,
            Some(&env.id),
            &state,
            ever_one_programs::StartOptions {
                workspace: Some(actor.workspace),
                created_by: actor.principal.account().map(|a| a.to_string()),
                on_conflict: None,
            },
        )
        .await?;
    crate::audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "deployment.environment_deploy",
        &format!("environment:{}", env.id),
        json!({ "program": started.id, "waves": order, "ordered_by": ordered_by,
                "cycles": cycles, "outside_window": input.outside_window }),
    )
    .await?;
    tx.commit().await.map_err(crate::store::pg)?;
    Ok(
        json!({ "program": started.id, "environment": env.id, "waves": order,
               "ordered_by": ordered_by, "cycles": cycles, "queued": started.queued }),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::json;

    use super::{Member, Planned, next_wave, references, waves};

    fn r(name: &str, deps: &[&str]) -> Member {
        Member {
            id: format!("res_{name}"),
            name: name.to_owned(),
            depends_on: deps.iter().map(|d| (*d).to_owned()).collect(),
        }
    }

    /// The order of `members` by `depends_on` alone (no `refs`).
    fn plan(members: &[Member]) -> Result<Vec<super::GroupNode>, String> {
        super::plan(members, &BTreeMap::new()).map(|p| p.nodes)
    }

    /// What each named resource's `refs` name.
    fn refs(pairs: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
        pairs
            .iter()
            .map(|(n, to)| {
                (
                    (*n).to_owned(),
                    to.iter().map(|t| (*t).to_owned()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn dependencies_deploy_first_and_a_failure_blocks_its_dependents() {
        // web → api → db; worker → db; docs alone; `cache` is not in the group.
        let mut nodes = plan(&[
            r("web", &["api"]),
            r("api", &["db", "cache"]),
            r("db", &[]),
            r("worker", &["db"]),
            r("docs", &[]),
        ])
        .unwrap();
        assert_eq!(
            waves(&nodes),
            [vec!["db", "docs"], vec!["api", "worker"], vec!["web"]]
        );
        let names = |w: &[usize], n: &[super::GroupNode]| -> Vec<String> {
            w.iter().map(|&i| n[i].name.clone()).collect()
        };
        let first = next_wave(&mut nodes, 5);
        assert_eq!(names(&first, &nodes), ["db", "docs"]);
        for &i in &first {
            nodes[i].program = Some(format!("prg_{i}"));
            nodes[i].outcome = Some("ready".into());
        }
        let second = next_wave(&mut nodes, 5);
        assert_eq!(names(&second, &nodes), ["api", "worker"]);
        nodes[second[0]].program = Some("prg_api".into());
        nodes[second[0]].outcome = Some("error".into());
        nodes[second[1]].program = Some("prg_worker".into());
        nodes[second[1]].outcome = Some("skipped".into());
        // `web` waited for `api`, which failed: it is not deployed.
        assert_eq!(next_wave(&mut nodes, 5), [] as [usize; 0]);
        assert_eq!(nodes[0].outcome.as_deref(), Some("blocked"));
    }

    #[test]
    fn a_wave_holds_at_most_the_concurrency() {
        let mut nodes = plan(&[r("a", &[]), r("b", &[]), r("c", &[])]).unwrap();
        assert_eq!(next_wave(&mut nodes, 2).len(), 2);
        assert_eq!(next_wave(&mut nodes, 0).len(), 1, "at least one at once");
    }

    #[test]
    fn a_cycle_is_refused() {
        let e = plan(&[r("a", &["b"]), r("b", &["a"]), r("c", &[])]).unwrap_err();
        assert!(e.starts_with("dependency-cycle"), "{e}");
        assert!(
            plan(&[r("a", &["a"])]).is_ok(),
            "a resource naming itself waits for nothing"
        );
    }

    #[test]
    fn a_specs_refs_name_resources_at_any_depth() {
        let spec = json!({
            "refs": { "DATABASE_URL": "db.url", "BAD": "no-dot", "N": 1 },
            "processes": [{ "name": "web", "refs": { "CACHE": "cache.url" } }],
            "jobs": [{ "refs": { "QUEUE": "queue.address" } }],
            "env": { "refs": "not a map of refs" }
        });
        assert_eq!(
            references(&spec).into_iter().collect::<Vec<_>>(),
            ["cache", "db", "queue"]
        );
    }

    #[test]
    fn with_no_depends_on_the_refs_order_the_group_through_resources_outside_it() {
        // web → api → (store, outside the group) → db; worker → db; docs alone.
        let members = [
            r("web", &[]),
            r("api", &[]),
            r("db", &[]),
            r("worker", &[]),
            r("docs", &[]),
        ];
        let refs = refs(&[
            ("web", &["api"]),
            ("api", &["store", "web-missing"]),
            ("store", &["db"]),
            ("worker", &["db"]),
            ("docs", &[]),
        ]);
        let Planned {
            nodes,
            ordered_by,
            cycles,
        } = super::plan(&members, &refs).unwrap();
        assert_eq!(ordered_by, "refs");
        assert_eq!(cycles, [] as [Vec<String>; 0]);
        assert_eq!(
            waves(&nodes),
            [vec!["db", "docs"], vec!["api", "worker"], vec!["web"]]
        );
    }

    #[test]
    fn a_declared_depends_on_wins_over_the_refs() {
        let members = [r("a", &[]), r("b", &["a"])];
        let refs = refs(&[("a", &["b"])]);
        let planned = super::plan(&members, &refs).unwrap();
        assert_eq!(planned.ordered_by, "depends_on");
        assert_eq!(waves(&planned.nodes), [vec!["a"], vec!["b"]]);
    }

    #[test]
    fn a_cycle_of_refs_deploys_in_parallel_after_what_it_needs_and_is_reported() {
        // a ↔ b (a cycle), b → c, d → a, e → e (itself).
        let members = [
            r("a", &[]),
            r("b", &[]),
            r("c", &[]),
            r("d", &[]),
            r("e", &[]),
        ];
        let refs = refs(&[
            ("a", &["b"]),
            ("b", &["a", "c"]),
            ("d", &["a"]),
            ("e", &["e"]),
        ]);
        let Planned {
            nodes,
            ordered_by,
            cycles,
        } = super::plan(&members, &refs).unwrap();
        assert_eq!(ordered_by, "refs");
        assert_eq!(cycles, [vec!["a", "b"]]);
        assert_eq!(waves(&nodes), [vec!["c", "e"], vec!["a", "b"], vec!["d"]]);
    }

    #[test]
    fn a_long_cycle_through_resources_outside_the_group_is_one_cycle() {
        // a → (x) → b → c → a; x is outside the group.
        let members = [r("a", &[]), r("b", &[]), r("c", &[])];
        let refs = refs(&[("a", &["x"]), ("x", &["b"]), ("b", &["c"]), ("c", &["a"])]);
        let planned = super::plan(&members, &refs).unwrap();
        assert_eq!(planned.cycles, [vec!["a", "b", "c"]]);
        assert_eq!(waves(&planned.nodes), [vec!["a", "b", "c"]]);
    }
}
