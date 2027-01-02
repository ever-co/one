//! Placement validation and workspace placement policies (spec 024 / H03 decisions 9, 9a).
//!
//! The `resources` plugin asks the `Placement` slot whether a resource may be placed on a target;
//! this module answers. The rules are checked in one order, and the first rule that fails is the
//! answer (plan §3):
//!
//! 1. **The caller's rights**: the caller may use the workspace's targets (`compute:read`).
//! 2. **Scope and offer**: the target is the workspace's own, or a platform target offered to it.
//!    A target of another workspace answers exactly as a target that does not exist. A platform
//!    target whose settings name a staff scope (spec 028 decision 30: the fleet target) takes
//!    placements only from staff holding it.
//! 3. **The workspace's placement policy** (the newest version): allowed target kinds, allowed
//!    regions, a minimum isolation level, a ceiling on the target's stated hourly cost.
//! 4. **Capabilities**: everything the workload needs ([`Requirements`]) is something the target
//!    can do. Each refusal names the capability key.
//! 5. **Constraints** of the placement: `arch`, `region`, `labels`, a label `selector`, and a
//!    server `group` (a saved selector, spec 025 decision 18).
//!
//! A policy is versioned: setting it writes a new version, the newest applies to the next
//! placement, and older versions stay for audit. A workspace without a policy allows everything
//! rule 2 allows.

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::{Requirements, TargetKind, TargetRow};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::{PlacementRequest, PlacementValidator};
use ever_one_tenancy::Access;
use serde_json::{Value, json};
use sqlx::Row;

use crate::targets::{self, ISOLATION_LEVELS};
use crate::{Deps, pg};

/// The key of a target's stated hourly cost in its `capacity` (an estimate spec H24 will compute;
/// until then a target that states none passes a cost ceiling).
const COST_KEY: &str = "hourly_cost_micro_usd";

/// A workspace's placement policy, one version of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Policy {
    pub(crate) version: i32,
    /// The target kinds a resource may be placed on; `None` allows every kind.
    pub(crate) kinds: Option<Vec<String>>,
    /// The regions a target must be in (data residency); `None` allows every region.
    pub(crate) regions: Option<Vec<String>>,
    /// The least isolation a platform target's offer must state.
    pub(crate) min_isolation: Option<String>,
    /// The most a target may state as its hourly cost, in millionths of a dollar.
    pub(crate) max_hourly_cost_micro_usd: Option<i64>,
}

fn rank(level: &str) -> Option<usize> {
    ISOLATION_LEVELS.iter().position(|l| *l == level)
}

impl Policy {
    fn refusal(&self, rule: &str, why: &str) -> Problem {
        Problem::new(
            "/target",
            format!("placement-policy v{}: rule `{rule}`: {why}", self.version),
        )
    }

    /// The rules of this policy the placement breaks, each naming its rule.
    fn check(&self, target: &TargetRow, isolation: Option<&str>) -> Vec<Problem> {
        let mut out = Vec::new();
        if let Some(kinds) = &self.kinds
            && !kinds.iter().any(|k| k == target.kind.as_str())
        {
            out.push(self.refusal(
                "allowed_target_kinds",
                &format!(
                    "target `{}` is a `{}`; allowed: {}",
                    target.name,
                    target.kind,
                    kinds.join(", ")
                ),
            ));
        }
        if let Some(regions) = &self.regions {
            let here = &target.capabilities.regions;
            if here.is_empty() || !here.iter().all(|r| regions.contains(r)) {
                out.push(self.refusal(
                    "allowed_regions",
                    &format!(
                        "target `{}` is in {}; allowed: {}",
                        target.name,
                        if here.is_empty() {
                            "no stated region".to_owned()
                        } else {
                            here.join(", ")
                        },
                        regions.join(", ")
                    ),
                ));
            }
        }
        // A workspace's own target is its own capacity: isolation from other workspaces is not
        // in question. A platform target is as isolated as its offer states.
        if let (Some(min), Some(offered)) = (&self.min_isolation, isolation)
            && rank(offered) < rank(min)
        {
            out.push(self.refusal(
                "min_isolation",
                &format!(
                    "target `{}` is offered at `{offered}`; at least `{min}` is required",
                    target.name
                ),
            ));
        }
        if let Some(max) = self.max_hourly_cost_micro_usd
            && let Some(cost) = target.capacity.get(COST_KEY).and_then(Value::as_i64)
            && cost > max
        {
            out.push(self.refusal(
                "max_hourly_cost",
                &format!(
                    "target `{}` states {cost} micro-USD an hour; at most {max} is allowed",
                    target.name
                ),
            ));
        }
        out
    }

    fn json(&self, created_by: Option<&str>, created_at: Option<&str>) -> Value {
        json!({
            "version": self.version,
            "allowed_target_kinds": self.kinds,
            "allowed_regions": self.regions,
            "min_isolation": self.min_isolation,
            "max_hourly_cost_micro_usd": self.max_hourly_cost_micro_usd,
            "created_by": created_by,
            "created_at": created_at,
        })
    }
}

fn policy_of(r: &sqlx::postgres::PgRow) -> Result<Policy, sqlx::Error> {
    Ok(Policy {
        version: r.try_get("version")?,
        kinds: r.try_get("allowed_target_kinds")?,
        regions: r.try_get("allowed_regions")?,
        min_isolation: r.try_get("min_isolation")?,
        max_hourly_cost_micro_usd: r.try_get("max_hourly_cost_micro_usd")?,
    })
}

const POLICY_COLUMNS: &str = "version, allowed_target_kinds, allowed_regions, min_isolation, \
     max_hourly_cost_micro_usd, created_by, created_at";

/// The policy in force: the newest version.
pub(crate) async fn current(
    deps: &Deps,
    workspace: WorkspaceId,
) -> Result<Option<Policy>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {POLICY_COLUMNS} FROM p_compute.placement_policies
          WHERE workspace_id = $1 ORDER BY version DESC LIMIT 1"
    )))
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    row.as_ref().map(policy_of).transpose().map_err(pg)
}

/// The `labels` constraint: every label asked, with its value, is on the target.
fn label_problems(at: &str, value: &Value, target: &TargetRow) -> Vec<Problem> {
    let mut out = Vec::new();
    match value.as_object() {
        Some(wanted) => {
            for (label, want) in wanted {
                // A value that is not a string matches no label: it is refused as it
                // is, and never passes because the target lacks the label too.
                let Some(want) = want.as_str() else {
                    out.push(Problem::new(
                        format!("{at}/{label}"),
                        format!("the label `{label}` is asked as a string"),
                    ));
                    continue;
                };
                if target.labels.get(label).map(String::as_str) != Some(want) {
                    out.push(Problem::new(
                        format!("{at}/{label}"),
                        format!(
                            "target `{}` does not carry the label `{label}={want}`",
                            target.name
                        ),
                    ));
                }
            }
        }
        None => out.push(Problem::new(at, "labels is an object of strings")),
    }
    out
}

/// A placement's `group`, resolved: its name and the workspace's selector of that name.
type Group<'a> = Option<(&'a str, Option<&'a crate::labels::Selector>)>;

/// The constraints a placement states, checked against the target's facts. Unknown keys are
/// refused: a typo must not read as "no constraint".
fn constraints(spec: &Value, target: &TargetRow, group: Group<'_>) -> Vec<Problem> {
    let mut out = Vec::new();
    let Some(map) = spec.as_object() else {
        return out;
    };
    let strings = |v: &Value| -> Option<Vec<String>> {
        match v {
            Value::String(s) => Some(vec![s.clone()]),
            Value::Array(items) => items
                .iter()
                .map(|i| i.as_str().map(str::to_owned))
                .collect(),
            _ => None,
        }
    };
    for (key, value) in map {
        let at = format!("/constraints/{key}");
        match key.as_str() {
            "arch" => match strings(value) {
                // An image built for several architectures runs where any of them does.
                Some(wanted) if wanted.iter().any(|a| target.capabilities.runs_arch(a)) => {}
                Some(wanted) => out.push(Problem::new(
                    at,
                    format!(
                        "capability `arch`: target `{}` runs {}; the workload is built for {}",
                        target.name,
                        if target.capabilities.arch.is_empty() {
                            "no stated architecture".to_owned()
                        } else {
                            target.capabilities.arch.join(", ")
                        },
                        wanted.join(", ")
                    ),
                )),
                None => out.push(Problem::new(at, "arch is a string or a list of strings")),
            },
            "region" => match value.as_str() {
                Some(region) if target.capabilities.regions.iter().any(|r| r == region) => {}
                Some(region) => out.push(Problem::new(
                    at,
                    format!(
                        "capability `regions`: target `{}` is not in `{region}`",
                        target.name
                    ),
                )),
                None => out.push(Problem::new(at, "region is a string")),
            },
            "labels" => out.extend(label_problems(&at, value, target)),
            "selector" => match value.as_str().map(crate::labels::Selector::parse) {
                Some(Ok(selector)) if selector.matches(&target.labels) => {}
                Some(Ok(_)) => out.push(Problem::new(
                    at,
                    format!(
                        "target `{}` does not match the selector `{}`",
                        target.name,
                        value.as_str().unwrap_or_default()
                    ),
                )),
                Some(Err(why)) => out.push(Problem::new(at, why)),
                None => out.push(Problem::new(at, "selector is a string (`tier=prod,zone!=a`)")),
            },
            "group" => match group {
                Some((_, Some(selector))) if selector.matches(&target.labels) => {}
                Some((name, Some(_))) => out.push(Problem::new(
                    at,
                    format!("target `{}` is not in the server group `{name}`", target.name),
                )),
                Some((name, None)) => {
                    out.push(Problem::new(at, format!("there is no server group `{name}`")));
                }
                None => out.push(Problem::new(at, "group is a server group's name")),
            },
            other => out.push(Problem::new(
                at,
                format!(
                    "`{other}` is not a constraint: `arch`, `region`, `labels`, `selector` or `group`"
                ),
            )),
        }
    }
    out
}

/// What `workload` needs that `target` cannot do, each problem naming the capability key, and
/// where its volumes cannot go (spec 034 / H13 decision 4). Nothing when the kind compiled no
/// workload from the spec (an image named by tag): the adapter's own plan refuses then, at
/// rollout.
fn unmet(
    target: &TargetRow,
    workload: Option<&ever_one_deploy_api::workload::Workload>,
) -> Vec<Problem> {
    let Some(workload) = workload else {
        return Vec::new();
    };
    let operator = runs_the_operator(target.kind, workload);
    let volumes = if operator {
        Vec::new()
    } else {
        ever_one_deploy_api::volume_target::placement_problems(
            target.kind,
            &target.capabilities,
            workload,
        )
    };
    target
        .capabilities
        .unmet(&needs_on(target.kind, workload))
        .into_iter()
        .chain(volumes)
        .map(|u| {
            Problem::new(
                "/target",
                format!(
                    "capability `{}`: target `{}` cannot run this: {}",
                    u.capability, target.name, u.message
                ),
            )
        })
        .collect()
}

/// Whether a target of `kind` runs `workload` as the objects an operator runs (spec 035 / H14):
/// an attached cluster or a `GitOps` target applies them in place of the processes.
fn runs_the_operator(kind: TargetKind, workload: &ever_one_deploy_api::workload::Workload) -> bool {
    !workload.cluster_objects.is_empty()
        && matches!(kind, TargetKind::Kubernetes | TargetKind::Gitops)
}

/// What `workload` needs of a target of `kind`. Where the operator's objects run, it is held
/// to the operator's needs, not to the processes its node form declares: its instances answer on
/// the operator's in-cluster Service, so no protocol is asked of the target, and they store
/// through a cluster's storage classes, which a `GitOps` target does not show, so nothing is
/// asked there.
fn needs_on(kind: TargetKind, workload: &ever_one_deploy_api::workload::Workload) -> Requirements {
    let mut needs = Requirements::of(workload);
    if runs_the_operator(kind, workload) {
        needs.tcp = false;
        needs.udp = false;
        needs.volumes &= kind == TargetKind::Kubernetes;
    }
    needs
}

/// Writes the audit row of a placement that needs privilege (spec 026 / H05 decision 11): a
/// target that allows it is a workspace's own server, and the row says who placed what there.
async fn audit_privilege(
    deps: &Deps,
    request: &PlacementRequest<'_>,
    target: &TargetRow,
) -> Result<(), OneError> {
    let needs = request.workload.map_or_default(Requirements::of);
    if !needs.privileged {
        return Ok(());
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(request.principal, "compute.placement_privileged")
            .in_workspace(request.workspace)
            .target(format!("target:{}", target.id))
            .data(json!({
                "target": target.id,
                "already_placed": request.placed,
            })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)
}

/// The host paths `request`'s workload mounts (bind volumes, spec 034 / H13 decision 12).
fn bind_paths<'a>(request: &PlacementRequest<'a>) -> Vec<&'a str> {
    request
        .workload
        .into_iter()
        .flat_map(|w| &w.volumes)
        .filter(|v| v.kind == ever_one_deploy_api::workload::VolumeKind::Bind)
        .filter_map(|v| v.host_path.as_deref())
        .collect()
}

/// The right to mount a host path: granted with the `admin` level only, so a
/// member needs it granted. A build without the `volumes` plugin knows no such right, and no one
/// mounts a host path there.
pub(crate) const BIND: &str = "volumes:bind";

/// Writes the audit row of a placement that mounts host paths (spec 034 / H13 decision 12): only
/// a workspace's own server allows it, and the row names the paths.
async fn audit_bind(
    deps: &Deps,
    request: &PlacementRequest<'_>,
    target: &TargetRow,
) -> Result<(), OneError> {
    let paths = bind_paths(request);
    if paths.is_empty() {
        return Ok(());
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(request.principal, "volumes.bind_mounted")
            .in_workspace(request.workspace)
            .target(format!("target:{}", target.id))
            .data(json!({
                "target": target.id,
                "host_paths": paths,
                "already_placed": request.placed,
            })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)
}

/// What fills the `Placement` slot.
pub(crate) struct Validator(pub(crate) Deps);

#[async_trait]
impl PlacementValidator for Validator {
    async fn validate(&self, request: PlacementRequest<'_>) -> Result<Vec<Problem>, OneError> {
        let deps = &self.0;
        let placement = request.placement;
        // 1. The caller's rights. A program acting for the platform has no account to check.
        if !matches!(request.principal, Principal::System)
            && Access::require_in(
                &deps.tenancy,
                request.principal,
                request.workspace,
                "compute:read",
            )
            .await
            .is_err()
        {
            return Ok(vec![Problem::new(
                "/target",
                "you may not use this workspace's targets (`compute:read`)",
            )]);
        }
        // Mounting a host path is a right of its own, checked whenever a workload with one is
        // placed or changed. A program acting for the platform passes.
        if !bind_paths(&request).is_empty()
            && !matches!(request.principal, Principal::System)
            && Access::require_in(&deps.tenancy, request.principal, request.workspace, BIND)
                .await
                .is_err()
        {
            return Ok(vec![Problem::new(
                "/volumes",
                format!(
                    "mounting a host path needs `{BIND}`, which comes with the admin level or a grant"
                ),
            )]);
        }
        if request.placed {
            // The resource already runs there and only its spec changed: the policy and the
            // offer are not applied again (a policy applies to the next placement). What the
            // changed workload needs must still be something the target can do. A target that
            // is gone answers nothing here; the rollout says so.
            let Some(target) = targets::by_id(deps, &placement.target).await? else {
                return Ok(Vec::new());
            };
            let lacking = unmet(&target, request.workload);
            if lacking.is_empty() {
                audit_privilege(deps, &request, &target).await?;
                audit_bind(deps, &request, &target).await?;
            }
            return Ok(lacking);
        }
        // 2. Scope and offer: another workspace's target answers as one that does not exist.
        let Some(usable) = targets::usable(deps, request.workspace, &placement.target).await?
        else {
            return Ok(vec![Problem::new(
                "/target",
                format!(
                    "no target `{}` is this workspace's or offered to it",
                    placement.target
                ),
            )]);
        };
        let target = &usable.row;
        // A platform target whose settings name a staff scope (spec 028 decision 30: the fleet
        // target, `admin:apps`) takes placements only from staff holding it, whatever its offers
        // say. A program acting for the platform passes.
        if let Some(scope) = target.staff_scope()
            && !matches!(request.principal, Principal::System)
            && deps.staff.require(request.principal, scope).await.is_err()
        {
            return Ok(vec![Problem::new(
                "/target",
                format!(
                    "target `{}` takes placements only from staff with `{scope}`",
                    target.name
                ),
            )]);
        }
        // 3. The workspace's placement policy.
        if let Some(policy) = current(deps, request.workspace).await? {
            let broken = policy.check(target, usable.isolation.as_deref());
            if !broken.is_empty() {
                return Ok(broken);
            }
        }
        // 4. Capabilities: what the workload needs, when its kind compiled one from the spec.
        let lacking = unmet(target, request.workload);
        if !lacking.is_empty() {
            return Ok(lacking);
        }
        // 5. Constraints. A pool is a node pool's (spec H26): no target has one yet.
        let group_name = placement.constraints.get("group").and_then(Value::as_str);
        let selector = match group_name {
            Some(name) => {
                crate::groups::selector(deps, &request.workspace.to_string(), name).await?
            }
            None => None,
        };
        let group = group_name.map(|name| (name, selector.as_ref()));
        let mut problems = constraints(&placement.constraints, target, group);
        if let Some(pool) = &placement.pool {
            problems.push(Problem::new(
                "/pool",
                format!("target `{}` has no pool `{pool}`", target.name),
            ));
        }
        if problems.is_empty() {
            audit_privilege(deps, &request, target).await?;
            audit_bind(deps, &request, target).await?;
        }
        Ok(problems)
    }
}

// ── the policy's own surface ─────────────────────────────────────────────────────────────────

fn ts(t: time::OffsetDateTime) -> Option<String> {
    t.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// The policy in force and its history, newest first.
pub(crate) async fn show(deps: &Deps, cx: &ActionContext) -> Result<Value, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {POLICY_COLUMNS} FROM p_compute.placement_policies
          WHERE workspace_id = $1 ORDER BY version DESC LIMIT 50"
    )))
    .bind(cx.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut versions = Vec::new();
    for r in &rows {
        let policy = policy_of(r).map_err(pg)?;
        let by: Option<String> = r.try_get("created_by").map_err(pg)?;
        let at: time::OffsetDateTime = r.try_get("created_at").map_err(pg)?;
        versions.push(policy.json(by.as_deref(), ts(at).as_deref()));
    }
    Ok(json!({ "policy": versions.first(), "versions": versions }))
}

fn string_list(input: &Value, key: &str, max: usize) -> Result<Option<Vec<String>>, OneError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if items.len() <= max => items
            .iter()
            .map(|i| {
                i.as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 63)
                    .map(str::to_owned)
                    .ok_or_else(|| OneError::invalid(format!("{key} is a list of short strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(OneError::invalid(format!(
            "{key} is a list of at most {max} strings, or null"
        ))),
    }
}

/// Writes the next version of the workspace's policy. Every rule left out (or null) is not
/// applied; an empty policy allows everything again.
pub(crate) async fn set(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let kinds = string_list(input, "allowed_target_kinds", TargetKind::ALL.len())?;
    if let Some(kinds) = &kinds
        && let Some(bad) = kinds.iter().find(|k| TargetKind::parse(k).is_none())
    {
        return Err(OneError::invalid(format!("`{bad}` is not a target kind")));
    }
    let regions = string_list(input, "allowed_regions", 50)?;
    let min_isolation = match input.get("min_isolation") {
        None | Some(Value::Null) => None,
        Some(Value::String(level)) if rank(level).is_some() => Some(level.clone()),
        Some(_) => {
            return Err(OneError::invalid(
                "min_isolation is `trusted`, `hardened`, `sandboxed` or `vm`",
            ));
        }
    };
    let max_cost = match input.get("max_hourly_cost_micro_usd") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_i64().filter(|n| *n >= 0).ok_or_else(|| {
            OneError::invalid("max_hourly_cost_micro_usd is a whole number of micro-USD, 0 or more")
        })?),
    };
    let ws = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // One writer at a time per workspace, so versions are gapless.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('compute.placement_policy:' || $1))")
        .bind(&ws)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let version: i32 = sqlx::query_scalar(
        "INSERT INTO p_compute.placement_policies
             (workspace_id, version, allowed_target_kinds, allowed_regions, min_isolation,
              max_hourly_cost_micro_usd, created_by)
         SELECT $1, coalesce(max(version), 0) + 1, $2, $3, $4, $5, $6
           FROM p_compute.placement_policies WHERE workspace_id = $1
         RETURNING version",
    )
    .bind(&ws)
    .bind(&kinds)
    .bind(&regions)
    .bind(&min_isolation)
    .bind(max_cost)
    .bind(cx.principal.account().map_or_default(|a| a.to_string()))
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.placement_policy_set")
            .in_workspace(cx.workspace)
            .target(format!("placement-policy:{ws}"))
            .data(json!({
                "version": version, "allowed_target_kinds": kinds, "allowed_regions": regions,
                "min_isolation": min_isolation, "max_hourly_cost_micro_usd": max_cost,
            })),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("compute:{ws}"),
            "compute.placement_policy_changed",
            json!({ "version": version }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    show(deps, cx).await
}

struct ShowPolicy(Option<Deps>);
struct SetPolicy(Option<Deps>);

fn started(deps: Option<&Deps>) -> Result<&Deps, OneError> {
    deps.ok_or_else(|| OneError::NotConfigured("the compute plugin is not started".into()))
}

#[async_trait]
impl Action for ShowPolicy {
    fn name(&self) -> &'static str {
        "compute.placement_policies.get"
    }
    fn description(&self) -> &'static str {
        "Show the workspace's placement policy (which target kinds and regions resources may be placed on, the least isolation, the cost ceiling) and its earlier versions."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn permission(&self) -> &'static str {
        "compute:read"
    }
    async fn run(&self, cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
        show(started(self.0.as_ref())?, cx).await
    }
}

#[async_trait]
impl Action for SetPolicy {
    fn name(&self) -> &'static str {
        "compute.placement_policies.set"
    }
    fn description(&self) -> &'static str {
        "Write a new version of the workspace's placement policy. A rule left out is not applied; the new version applies to the next placement and never to resources already placed."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {
            "allowed_target_kinds": { "type": ["array", "null"], "items": { "type": "string" },
                "description": "Target kinds resources may be placed on (`node`, `kubernetes`, …)" },
            "allowed_regions": { "type": ["array", "null"], "items": { "type": "string" },
                "description": "Regions a target must be in (data residency)" },
            "min_isolation": { "type": ["string", "null"],
                "description": "The least isolation a platform target's offer must state: `trusted`, `hardened`, `sandboxed` or `vm`" },
            "max_hourly_cost_micro_usd": { "type": ["integer", "null"], "minimum": 0,
                "description": "The most a target may state as its hourly cost, in millionths of a dollar" }
        }, "additionalProperties": false })
    }
    fn permission(&self) -> &'static str {
        "compute:manage"
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        set(started(self.0.as_ref())?, cx, &input).await
    }
}

/// The policy actions.
pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(ShowPolicy(deps.cloned())),
        Arc::new(SetPolicy(deps.cloned())),
    ]
}

async fn show_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.placement_policies.get", json!({}))
        .await
        .map(Json)
}

async fn set_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "compute.placement_policies.set", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

/// The policy routes, to merge into the plugin's router.
pub(crate) fn router(h: targets::Http) -> Router {
    Router::new()
        .route(
            "/placement-policies",
            axum::routing::get(show_route).post(set_route),
        )
        .with_state(h)
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload_target::{Capabilities, TargetKind, TargetRow};
    use serde_json::json;

    use super::{Policy, constraints, needs_on};

    fn target() -> TargetRow {
        let mut t = TargetRow::new("tgt_1", TargetKind::Node, "box-1");
        t.capabilities = Capabilities {
            arch: vec!["x86_64".into()],
            regions: vec!["fra1".into()],
            ..Capabilities::default()
        };
        t.labels.insert("tier".into(), "prod".into());
        t.capacity = json!({ "hourly_cost_micro_usd": 50_000 });
        t
    }

    fn open() -> Policy {
        Policy {
            version: 3,
            kinds: None,
            regions: None,
            min_isolation: None,
            max_hourly_cost_micro_usd: None,
        }
    }

    #[test]
    fn a_policy_names_the_rule_it_refuses_with() {
        let target = target();
        // The control: a policy with no rule, and one the target is inside of, refuse nothing.
        assert_eq!(
            open().check(&target, Some("trusted")),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        let inside = Policy {
            kinds: Some(vec!["node".into(), "kubernetes".into()]),
            regions: Some(vec!["fra1".into(), "ams3".into()]),
            min_isolation: Some("hardened".into()),
            max_hourly_cost_micro_usd: Some(50_000),
            ..open()
        };
        assert_eq!(
            inside.check(&target, Some("sandboxed")),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        // The workspace's own target: isolation from others is not in question.
        assert_eq!(
            inside.check(&target, None),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );

        let cases = [
            (
                Policy {
                    kinds: Some(vec!["kubernetes".into()]),
                    ..open()
                },
                "allowed_target_kinds",
            ),
            (
                Policy {
                    regions: Some(vec!["ams3".into()]),
                    ..open()
                },
                "allowed_regions",
            ),
            (
                Policy {
                    min_isolation: Some("sandboxed".into()),
                    ..open()
                },
                "min_isolation",
            ),
            (
                Policy {
                    max_hourly_cost_micro_usd: Some(49_999),
                    ..open()
                },
                "max_hourly_cost",
            ),
        ];
        for (policy, rule) in cases {
            let refused = policy.check(&target, Some("hardened"));
            assert_eq!(refused.len(), 1, "{rule}");
            assert!(
                refused[0]
                    .message
                    .contains(&format!("placement-policy v3: rule `{rule}`")),
                "{}",
                refused[0].message
            );
        }
        // A target that states no region is outside every residency rule; one that states no
        // cost passes a cost ceiling.
        let mut vague = target.clone();
        vague.capabilities.regions.clear();
        vague.capacity = json!({});
        assert_eq!(
            Policy {
                regions: Some(vec!["fra1".into()]),
                ..open()
            }
            .check(&vague, None)
            .len(),
            1
        );
        assert_eq!(
            Policy {
                max_hourly_cost_micro_usd: Some(1),
                ..open()
            }
            .check(&vague, None),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
    }

    #[test]
    fn constraints_are_checked_against_the_targets_facts() {
        let target = target();
        // The control: constraints the target meets.
        assert_eq!(
            constraints(
                &json!({ "arch": ["arm64", "x86_64"], "region": "fra1", "labels": { "tier": "prod" } }),
                &target,
                None
            ),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        assert_eq!(
            constraints(&json!({}), &target, None),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        let refused = constraints(&json!({ "arch": "arm64" }), &target, None);
        assert_eq!(refused.len(), 1);
        assert!(
            refused[0].message.contains("capability `arch`"),
            "{}",
            refused[0].message
        );
        assert_eq!(refused[0].pointer, "/constraints/arch");
        assert_eq!(
            constraints(&json!({ "region": "ams3" }), &target, None).len(),
            1
        );
        assert_eq!(
            constraints(&json!({ "labels": { "tier": "test" } }), &target, None).len(),
            1
        );
        // A typo is not "no constraint".
        let typo = constraints(&json!({ "archs": "x86_64" }), &target, None);
        assert!(
            typo[0].message.contains("is not a constraint"),
            "{}",
            typo[0].message
        );
    }

    /// A label constraint that is not a string is refused, on a label the target has and on
    /// one it lacks (the second once read as "no constraint").
    #[test]
    fn a_label_constraint_is_a_string() {
        let target = target();
        assert_eq!(
            constraints(&json!({ "labels": { "tier": "prod" } }), &target, None),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        for bad in [
            json!({ "labels": { "tier": 1 } }),
            json!({ "labels": { "zone": 1 } }),
            json!({ "labels": { "zone": null } }),
        ] {
            let problems = constraints(&bad, &target, None);
            assert_eq!(problems.len(), 1, "{bad}: {problems:?}");
            assert!(problems[0].message.contains("as a string"), "{problems:?}");
        }
        let missing = constraints(&json!({ "labels": { "zone": "a" } }), &target, None);
        assert!(missing[0].message.contains("`zone=a`"), "{missing:?}");
    }

    /// Spec 025 decision 18: a placement names a label selector or a server group, matched
    /// against the target's labels (a node's are its server's plus `ever.*`).
    #[test]
    fn selectors_and_groups_select_targets_by_label() {
        let target = target();
        assert_eq!(
            constraints(&json!({ "selector": "tier=prod" }), &target, None),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        assert_eq!(
            constraints(&json!({ "selector": "tier=prod,!spot" }), &target, None),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        let other = constraints(&json!({ "selector": "tier=test" }), &target, None);
        assert!(other[0].message.contains("does not match"), "{other:?}");
        let broken = constraints(&json!({ "selector": "tier=pr od" }), &target, None);
        assert!(broken[0].message.contains("not a selector"), "{broken:?}");
        let prod = crate::labels::Selector::parse("tier=prod").unwrap();
        let test = crate::labels::Selector::parse("tier=test").unwrap();
        let spec = json!({ "group": "prod" });
        assert_eq!(
            constraints(&spec, &target, Some(("prod", Some(&prod)))),
            [] as [ever_one_resources_api::schema::Problem; 0]
        );
        let outside = constraints(&spec, &target, Some(("prod", Some(&test))));
        assert!(
            outside[0].message.contains("not in the server group"),
            "{outside:?}"
        );
        let unknown = constraints(&spec, &target, Some(("prod", None)));
        assert!(
            unknown[0].message.contains("no server group"),
            "{unknown:?}"
        );
        let typed = constraints(&json!({ "group": 3 }), &target, None);
        assert_eq!(typed.len(), 1, "{typed:?}");
    }
    /// Spec 035 / H14: where an operator's objects run, a database is held to the operator's
    /// needs, not to the TCP port and volume of the processes its node form declares; a node
    /// target still runs those processes.
    #[test]
    fn an_operators_workload_is_held_to_the_operators_needs() {
        use ever_one_deploy_api::workload::Workload;
        let mut workload: Workload = serde_json::from_value(json!({
            "processes": [{
                "name": "db",
                "image": { "registry": "docker.io", "repository": "library/postgres",
                           "digest": format!("sha256:{}", "1".repeat(64)) },
                "ports": [{ "name": "pg", "port": 5432, "expose": "internal" }],
            }],
            "cluster_objects": [{ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
                                  "metadata": { "name": "main" } }]
        }))
        .unwrap();
        workload.volumes = vec![ever_one_deploy_api::workload::WorkloadVolume::named(
            "data",
            None,
            Some(1024),
        )];
        let gitops = needs_on(TargetKind::Gitops, &workload);
        assert!(
            gitops.operator && !gitops.tcp && !gitops.volumes,
            "{gitops:?}"
        );
        let cluster = needs_on(TargetKind::Kubernetes, &workload);
        assert!(
            !cluster.tcp && cluster.volumes,
            "through its storage classes"
        );
        // The control: a node runs the processes, port and volume.
        let node = needs_on(TargetKind::Node, &workload);
        assert!(node.tcp && node.volumes, "{node:?}");
        assert!(
            !Capabilities::default()
                .unmet(&gitops)
                .iter()
                .any(|u| u.capability == "protocols.tcp")
        );
    }
}
