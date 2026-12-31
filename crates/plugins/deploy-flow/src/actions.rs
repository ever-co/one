//! The plugin's actions (spec 083 decision 12, deviation D1): `deploy-flow.detect`,
//! `deploy-flow.plan`, `deploy-flow.get`, `deploy-flow.targets`, `deploy-flow.list`,
//! `deploy-flow.search_public`, `deploy-flow.search_hosts`. One
//! implementation each, behind `/v1/actions`, MCP (`deploy-flow__detect`, …), the assistant and
//! the routes under `/v1/deploy-flow`; the permission is checked and the input validated before a
//! body runs.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_image_registry_api::RegistryReaders;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_preflight_api::{Finding, has_blocker};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::detect::{self, DetectInput};
use crate::errors::{self, Reason};
use crate::plan::{self, Choices, Lookups};
use crate::store::{self, NewFlow};
use crate::{Deps, ids};

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the deploy-flow plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

/// The largest page a list answers.
const MAX_LIMIT: i64 = 100;
/// The page a list answers without a `limit`.
const DEFAULT_LIMIT: i64 = 20;

fn detect_schema() -> Value {
    json!({ "type": "object", "properties": detect::input_properties(),
            "required": ["repository"], "additionalProperties": false })
}

fn create_schema() -> Value {
    let mut schema = plan_schema();
    if let Some(props) = schema["properties"].as_object_mut() {
        props.extend(crate::create::properties());
    }
    schema
}

/// What a plan's schema says of each [`OVERRIDES`] field beside `flow`: `null` is one left out
/// ([`given`]), so it cannot clear what the flow keeps. Not of `port_values`, which a flow never
/// keeps ([`PORT_VALUES_NOTE`]).
const OVERRIDE_NOTE: &str = "With `flow`, it takes the place of the flow's own and detects again; \
     `null` is left out (the flow's own stays), and only a new flow goes back to the detected value.";

/// What a plan's schema says of `port_values` beside `flow`: a flow
/// never keeps them, so they are for the plan that gives them, and a plan without them reads
/// without them.
const PORT_VALUES_NOTE: &str = "With `flow`, they are for this plan only and detect again: a flow \
     never keeps them, so a plan without them (or with `null`) reads without them.";

fn plan_schema() -> Value {
    let mut properties = detect::input_properties();
    for key in OVERRIDES {
        let note = if key == "port_values" {
            PORT_VALUES_NOTE
        } else {
            OVERRIDE_NOTE
        };
        if let Some(description) = properties
            .get_mut(key)
            .and_then(|p| p.get_mut("description"))
            && let Some(words) = description.as_str()
        {
            *description = Value::from(format!("{words} {note}"));
        }
    }
    properties.insert(
        "flow".into(),
        json!({ "type": "string", "maxLength": 64, "description": "A detected flow (dfl_…); without one, `repository` is detected first." }),
    );
    properties.extend(plan::choice_properties());
    json!({ "type": "object", "properties": properties, "additionalProperties": false })
}

/// The account that asks (a flow is someone's).
pub(crate) fn account_of(principal: &Principal) -> Result<String, OneError> {
    principal.account().map(|a| a.to_string()).ok_or_else(|| {
        OneError::forbidden("a deploy flow is started by a signed-in account or its key")
    })
}

/// A flow is its creator's: only the account that started it plans it again, creates it or retries
/// it. Anyone holding `deploy-flow:read` still reads it.
///
/// # Errors
/// [`OneError::Forbidden`] for anyone else.
pub(crate) fn creator_only(flow: &store::Flow, caller: &str) -> Result<(), OneError> {
    if flow.created_by == caller {
        Ok(())
    } else {
        Err(OneError::forbidden(
            "only the account that started this flow may plan, create or retry it: detect the repository yourself to start your own",
        ))
    }
}

/// Counts one hit of `what` for the person in the workspace; refuses past `limit` a minute (0: no
/// limit). The window is each person's: one member reading in a loop does not
/// stop the others.
async fn rate(
    deps: &Deps,
    cx: &ActionContext,
    what: &str,
    limit: u32,
    reason: Reason,
) -> Result<(), OneError> {
    if limit == 0 {
        return Ok(());
    }
    let who = cx
        .principal
        .account()
        .map_or_else(|| "system".to_owned(), |a| a.to_string());
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let within = ever_one_auth::rate::hit_sliding(
        &mut conn,
        &format!("deploy-flow:{what}:{}:{who}", cx.workspace),
        60,
        i32::try_from(limit).unwrap_or(i32::MAX),
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(OneError::from)?;
    if within {
        Ok(())
    } else {
        Err(errors::refuse(
            reason,
            &format!(
                "at most {limit} a minute for each person in a workspace; try again in a minute"
            ),
        ))
    }
}

fn findings_json(findings: &[Finding]) -> Value {
    serde_json::to_value(findings).unwrap_or_else(|_| json!([]))
}

/// Detects and records a new `detected` flow; `(flow id, detection, the input as stored)`. The
/// stored input names a found repository as `host:owner/name`, never by the address as typed.
async fn detect_and_record(
    deps: &Deps,
    cx: &ActionContext,
    input: &DetectInput,
) -> Result<(String, Value, DetectInput), OneError> {
    let created_by = account_of(&cx.principal)?;
    rate(
        deps,
        cx,
        "detect",
        deps.settings.detect_per_minute,
        Reason::DetectRateLimited,
    )
    .await?;
    // The host is read before any transaction opens.
    let detection = detect::run(deps, cx, input).await?;
    let id = ids::flow();
    let mut stored = input.clone();
    if let (Some(host), Some(repo)) = (
        detection["source"]["host"].as_str(),
        detection["source"]["repo"].as_str(),
    ) {
        stored.repository = format!("{host}:{repo}");
    }
    let stored_input = serde_json::to_value(&stored).map_err(OneError::internal)?;
    let findings = detection["findings"].clone();
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::insert(
        &mut tx,
        &NewFlow {
            id: &id,
            workspace: cx.workspace,
            created_by: &created_by,
            principal: &cx.principal,
            surface: input.surface.as_deref().unwrap_or("api"),
            input: &stored_input,
            detection: &detection,
            findings: &findings,
        },
    )
    .await?;
    store::publish(
        &mut tx,
        cx.workspace,
        store::DETECTED,
        store::event(&id, "detected"),
    )
    .await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "deploy-flow.detect",
        &id,
        json!({ "kind": detection["kind"], "found": detection["found"] }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok((id, detection, stored))
}

action!(
    Detect,
    "deploy-flow.detect",
    "Read a Git repository (or an image reference) and answer what it is and what a deploy would need: kind, framework, build and start, port, variables by name, what it wants attached, and the next things to supply. Creates nothing but the flow's own record; at most 40 files and 2 MiB are read.",
    "deploy-flow:read",
    detect_schema(),
    |deps, cx, input| {
        let input: DetectInput =
            serde_json::from_value(input).map_err(|e| errors::invalid(&e.to_string()))?;
        let (id, detection, _) = detect_and_record(deps, cx, &input).await?;
        Ok(json!({ "flow": id, "status": "detected", "detection": detection }))
    }
);

action!(
    PlanAction,
    "deploy-flow.plan",
    "The dry run: every operation creating this deploy would run (project, environment, database, resource, variables by name, domain, push trigger, first deploy) with its exact input, what is skipped and why, what a flow never does, the pre-flight findings and the plan's hash. Changes nothing outside the flow's own record.",
    "deploy-flow:read",
    plan_schema(),
    |deps, cx, input| plan_flow(deps, cx, input).await
);

/// A plan computed for a flow, not yet recorded on it.
pub(crate) struct Planned {
    /// The flow.
    pub(crate) id: String,
    /// The plan document every surface answers.
    pub(crate) doc: Value,
    /// The input as stored: the detect input (names, never values) and the choices.
    stored_input: Value,
    /// A new detection, when the plan detected again.
    detection: Option<Value>,
    findings: Value,
    hash: String,
    operations: usize,
    blocked: bool,
}

impl Planned {
    /// The create's steps: one per operation, `(seq, op, subject)`.
    pub(crate) fn steps(&self) -> Vec<(i32, String, String)> {
        self.doc["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| {
                Some((
                    i32::try_from(o["seq"].as_u64()?).ok()?,
                    o["op"].as_str()?.to_owned(),
                    o["subject"].as_str()?.to_owned(),
                ))
            })
            .collect()
    }
}

/// `deploy-flow.plan`: the plan computed, then recorded on its flow under the row's lock.
pub(crate) async fn plan_flow(
    deps: &Deps,
    cx: &ActionContext,
    input: Value,
) -> Result<Value, OneError> {
    let planned = compute_plan(deps, cx, input).await?;
    record(deps, cx, &planned).await?;
    Ok(planned.doc)
}

/// Records `planned` in a transaction of its own (a plan, or the new plan a refused create shows).
pub(crate) async fn record(
    deps: &Deps,
    cx: &ActionContext,
    planned: &Planned,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::get(&mut tx, cx.workspace, &planned.id, true)
        .await?
        .ok_or_else(|| OneError::not_found(format!("flow `{}`", planned.id)))?;
    record_plan(&mut tx, cx, planned).await?;
    tx.commit().await.map_err(store::pg)
}

/// Writes `planned` on its flow, with its event and audit row, in the caller's transaction, which
/// holds the flow's row lock. A create that took the flow first wins: nothing is written and the
/// plan is refused (`flow_state`).
pub(crate) async fn record_plan(
    tx: &mut sqlx::PgConnection,
    cx: &ActionContext,
    planned: &Planned,
) -> Result<(), OneError> {
    let written = store::set_plan(
        tx,
        cx.workspace,
        &planned.id,
        &store::NewPlan {
            input: &planned.stored_input,
            detection: planned.detection.as_ref(),
            plan: &planned.doc,
            hash: &planned.hash,
            findings: &planned.findings,
        },
    )
    .await?;
    if !written {
        return Err(errors::refuse(
            Reason::FlowState,
            "the flow was created meanwhile: plan a new one",
        ));
    }
    store::publish(
        tx,
        cx.workspace,
        store::PLANNED,
        store::event(&planned.id, "planned"),
    )
    .await?;
    store::audit(
        tx,
        &cx.principal,
        cx.workspace,
        "deploy-flow.plan",
        &planned.id,
        json!({ "operations": planned.operations, "blocked": planned.blocked,
                "plan_hash": planned.hash }),
    )
    .await
}

/// The plan of `input` (a new detection, or a flow of the caller's): computed, not recorded.
#[allow(
    clippy::too_many_lines,
    reason = "read the choices, find the detection, plan, check: one pass"
)]
pub(crate) async fn compute_plan(
    deps: &Deps,
    cx: &ActionContext,
    input: Value,
) -> Result<Planned, OneError> {
    let choices: Choices = {
        let mut only = serde_json::Map::new();
        for key in plan::choice_properties().keys() {
            if let Some(v) = input.get(key) {
                only.insert(key.clone(), v.clone());
            }
        }
        serde_json::from_value(Value::Object(only)).map_err(|e| errors::invalid(&e.to_string()))?
    };
    if let Some(bad) = choices
        .variables
        .keys()
        .find(|n| !plan::valid_variable_name(n))
    {
        return Err(errors::invalid(&format!(
            "`{bad}` is not a variable name ([A-Za-z_][A-Za-z0-9_]*, at most 128)"
        )));
    }
    plan::DatabaseChoice::parse(choices.database.as_deref())?;
    let mut detect_fields = serde_json::Map::new();
    for key in detect::input_properties().keys() {
        if let Some(v) = input.get(key) {
            detect_fields.insert(key.clone(), v.clone());
        }
    }
    let (id, detection, detected_input, detected_again) =
        if let Some(flow) = input.get("flow").and_then(Value::as_str) {
            planned_flow(deps, cx, flow, detect_fields).await?
        } else {
            if !detect_fields.contains_key("repository") {
                return Err(errors::invalid("`flow` or `repository` is required"));
            }
            let detect_input: DetectInput = serde_json::from_value(Value::Object(detect_fields))
                .map_err(|e| errors::invalid(&e.to_string()))?;
            let (id, detection, stored) = detect_and_record(deps, cx, &detect_input).await?;
            (id, detection, stored, false)
        };
    // A generic source flow must never manufacture build operations, a public
    // route or a database for an App whose own document governs the release.
    if detection["app_document"].is_object() {
        let mut source = plan_source(&detection);
        source["app_document"] = detection["app_document"].clone();
        let hash = plan::plan_hash(&source, &json!([]), &json!([]));
        let findings = detection["findings"].clone();
        let doc = json!({
            "version":plan::VERSION, "flow":id, "source":source, "names":{},
            "operations":[], "skipped":[], "findings":findings, "blocked":true,
            "not_done":plan::NOT_DONE, "next_actions":[], "plan_hash":hash,
        });
        return Ok(Planned {
            id,
            doc,
            stored_input: json!({"detect":detected_input,"choices":choices}),
            detection: detected_again.then_some(detection),
            findings,
            hash,
            operations: 0,
            blocked: true,
        });
    }
    let target = detected_input.target.clone();
    let names = plan::names(deps, cx, &detection, &choices, target.clone()).await?;
    let public_connection = public_connection_exists(deps, cx, &detection).await;
    // A stack is mapped once, with the workspace's registries: its spec is the plan's resource
    // and its findings are the plan's.
    let registries = registries_of(&deps.registries, cx.workspace, &detection).await;
    let stack = plan::stack_of(&detection, &choices, &registries);
    let (ops, skipped) = {
        let permission = |name: &str| deps.actions.get(name).map(|a| a.permission());
        let lookups = Lookups {
            permission: &permission,
            public_connection,
            deploy: deps.deploys.is_installed(),
            build: deps.builds.builder().is_ok(),
            stack: stack.as_ref(),
        };
        plan::operations(&detection, &choices, &names, &lookups)
    };
    let preflight = plan::preflight_input(cx, &detection, &choices, &names, target, &ops);
    let mut checks = deps.checks.run(&preflight).await;
    // What the stack's resource cannot hold, and what it leaves to the person.
    if let Some(stack) = stack {
        checks.extend(stack.findings);
    }
    let findings = plan::merge(&detection, checks);
    let source = plan_source(&detection);
    let operations = serde_json::to_value(&ops).map_err(OneError::internal)?;
    let skipped = serde_json::to_value(&skipped).map_err(OneError::internal)?;
    let hash = plan::plan_hash(&source, &operations, &skipped);
    let doc = json!({
        "version": plan::VERSION,
        "flow": id,
        "source": source,
        "names": { "project": names.project, "project_exists": names.project_exists,
                   "environment": names.environment, "resource": names.resource },
        "operations": operations,
        "skipped": skipped,
        "findings": findings_json(&findings),
        "blocked": has_blocker(&findings),
        "not_done": plan::NOT_DONE,
        "next_actions": next_actions(&detection, &findings),
        "plan_hash": hash,
    });
    let stored_input = json!({
        "detect": detected_input,
        "choices": choices,
    });
    Ok(Planned {
        id,
        doc,
        stored_input,
        detection: detected_again.then_some(detection),
        findings: findings_json(&findings),
        hash,
        operations: ops.len(),
        blocked: has_blocker(&findings),
    })
}

/// The detect input fields a plan of an existing flow may change; the rest name the repository,
/// which a flow keeps. `port_values` is never stored: a plan that gives them detects again
/// with them, and one that does not detects again, if it does, without them.
pub(crate) const OVERRIDES: [&str; 7] = [
    "connection",
    "ref",
    "root",
    "port",
    "target",
    "builder",
    "port_values",
];

/// The flow `flow` of the workspace, ready to plan again: its detection, and its detect input.
/// Only the account that started it plans it again ([`creator_only`]). Detect fields given with
/// it (`port`, `root`, `ref`, `connection`, `target`, `builder`, `port_values`: the answers to
/// `pick_port`, `pick_root`, a stack's `set_port_values`, "Change" on Detected, …)
/// override the stored input and detect again; either way the plan counts in the person's
/// detection window (it reads the repository's facts again).
async fn planned_flow(
    deps: &Deps,
    cx: &ActionContext,
    flow: &str,
    fields: serde_json::Map<String, Value>,
) -> Result<(String, Value, DetectInput, bool), OneError> {
    let fields = given(fields);
    if let Some(named) = fields
        .keys()
        .find(|k| *k != "surface" && !OVERRIDES.contains(&k.as_str()))
    {
        return Err(errors::invalid(&format!(
            "`{named}` names the repository, which a flow keeps: give either `flow` or `repository`, not both"
        )));
    }
    if !ids::valid(flow) {
        return Err(OneError::not_found(format!("flow `{flow}`")));
    }
    let row = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::get(&mut conn, cx.workspace, flow, false)
            .await?
            .ok_or_else(|| OneError::not_found(format!("flow `{flow}`")))?
    };
    creator_only(&row, &account_of(&cx.principal)?)?;
    if !matches!(row.status.as_str(), "detected" | "planned") {
        return Err(errors::refuse(
            Reason::FlowState,
            &format!("the flow is {}: plan a new one", row.status),
        ));
    }
    let stored: DetectInput = serde_json::from_value(row.input.clone())
        .or_else(|_| serde_json::from_value(row.input.get("detect").cloned().unwrap_or_default()))
        .map_err(OneError::internal)?;
    rate(
        deps,
        cx,
        "detect",
        deps.settings.detect_per_minute,
        Reason::DetectRateLimited,
    )
    .await?;
    if !fields.keys().any(|k| OVERRIDES.contains(&k.as_str())) {
        return Ok((row.id, row.detection.unwrap_or_default(), stored, false));
    }
    let merged = merged_input(&stored, &fields)?;
    let detection = detect::run(deps, cx, &merged).await?;
    Ok((row.id, detection, merged, true))
}

/// The fields given: a field set to `null` says what leaving it out says, as the host's
/// validator reads it (what MCP clients send for every property they leave out), so it neither
/// overrides the stored input nor detects again.
pub(crate) fn given(fields: serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    fields.into_iter().filter(|(_, v)| !v.is_null()).collect()
}

/// The stored detect input with the override fields given in place of its own. Another directory,
/// ref or connection is read afresh: a builder asked for what was there goes, unless it is asked
/// again, so a builder that directory does not offer never sticks.
fn merged_input(
    stored: &DetectInput,
    fields: &serde_json::Map<String, Value>,
) -> Result<DetectInput, OneError> {
    let mut merged = serde_json::to_value(stored).map_err(OneError::internal)?;
    // A field set to `null` is one left out ([`given`]).
    let fields = given(fields.clone());
    let moved = ["root", "ref", "connection"]
        .iter()
        .any(|k| fields.get(*k).is_some_and(|v| merged.get(*k) != Some(v)));
    if moved
        && !fields.contains_key("builder")
        && let Some(input) = merged.as_object_mut()
    {
        input.remove("builder");
    }
    for (key, value) in fields
        .iter()
        .filter(|(k, _)| OVERRIDES.contains(&k.as_str()))
    {
        merged[key.as_str()] = value.clone();
    }
    serde_json::from_value(merged).map_err(|e| errors::invalid(&e.to_string()))
}

/// The plan's source: the repository (without anything secret) or the image.
fn plan_source(detection: &Value) -> Value {
    let source = &detection["source"];
    if let Some(image) = source.get("image") {
        return json!({ "image": image });
    }
    json!({
        "host": source.get("host"),
        "repo": source.get("repo").or_else(|| source.get("address")),
        "connection": source.get("connection"),
        "ref": source.get("ref"),
        "commit": source.get("commit"),
        "root": detection.get("root"),
    })
}

/// The next things to supply: the detection's, then each blocker's, `ready` when none and no
/// finding blocks (a blocker that asks for nothing, a bind mount, never leaves
/// a blocked plan `ready`). A stack's blockers are the plan's, since the plan plans the stack, so
/// what they ask for stays.
pub(crate) fn next_actions(detection: &Value, findings: &[Finding]) -> Vec<String> {
    let mut out: Vec<String> = detection["next_actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter(|v| *v != "ready")
        .map(str::to_owned)
        .collect();
    for f in findings.iter().filter(|f| f.is_blocker()) {
        if let Some(next) = f.next {
            let code = next.as_str().to_owned();
            if !out.contains(&code) {
                out.push(code);
            }
        }
    }
    if out.is_empty() && !has_blocker(findings) {
        out.push("ready".into());
    }
    out
}

/// What `workspace`'s registries answer for the hosts a stack's services pull an image from by
/// tag ([`plan::stack::pulled_hosts`]): the stack build pins a tag of a host the workspace has a
/// registry connection for to a digest through it, and keeps any other tag, which no deploy runs.
/// The plan asks only whether there is one, as the build asks for it: no registry is opened and no
/// credential read. A host whose answer fails is `unchecked`: its tag is planned as if the host
/// were connected, so a passing failure does not block a plan, and a warning says so. Nothing else
/// would: a build that then finds no registry for the host keeps the tag without a word, and the
/// release fails as the image does not resolve to a digest. Any other detection than a stack asks
/// nothing.
async fn registries_of(
    readers: &RegistryReaders,
    workspace: WorkspaceId,
    detection: &Value,
) -> plan::stack::Registries {
    let mut registries = plan::stack::Registries::default();
    if detection["kind"] != "stack" {
        return registries;
    }
    for host in plan::stack::pulled_hosts(detection) {
        match readers.has_host(workspace, &host).await {
            Ok(false) => {}
            Ok(true) => {
                registries.connected.insert(host);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    host = %host,
                    "deploy-flow: a stack's registry lookup failed for this host; its images run by \
                     tag are planned as if connected, and the plan warns stack.registry_unchecked"
                );
                registries.unchecked.insert(host);
            }
        }
    }
    registries
}

/// Whether the workspace has a public (`none`) connection of the detected host already.
async fn public_connection_exists(deps: &Deps, cx: &ActionContext, detection: &Value) -> bool {
    let Some(host) = detection["source"]["host"].as_str() else {
        return false;
    };
    ever_one_plugin_api::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "sources.connections",
        json!({}),
    )
    .await
    .ok()
    .and_then(|v| v.as_array().cloned())
    .is_some_and(|list| {
        list.iter()
            .any(|c| c["host"] == host && c["kind"] == "none" && c["status"] == "ok")
    })
}

action!(
    Get,
    "deploy-flow.get",
    "Show one flow: its status, what was detected, the plan, the findings, the steps of its create program and its result.",
    "deploy-flow:read",
    json!({ "type": "object", "properties": {
        "flow": { "type": "string", "maxLength": 64, "description": "The flow's id (dfl_…)." }
    }, "required": ["flow"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "flow")?;
        if !ids::valid(id) {
            return Err(OneError::not_found(format!("flow `{id}`")));
        }
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let flow = store::get(&mut conn, cx.workspace, id, false)
            .await?
            .ok_or_else(|| OneError::not_found(format!("flow `{id}`")))?;
        let steps = store::steps(&mut conn, cx.workspace, id).await?;
        Ok(flow.view(&steps))
    }
);

action!(
    Targets,
    "deploy-flow.targets",
    "List where a flow's deploy can run, before a target is chosen: the workspace's own targets and those offered to it, each with what it lacks for this deploy (public ingress for an app or an image with a port, a stack or a static site; a build, when the target does not build and the workspace has no builder of its own or Ever-managed; a stack's volumes), and what is said only (`notes`: the build, done on the workspace's builders, or not known while a builder of the workspace does not answer). Needs the compute plugin and `compute:read`.",
    "deploy-flow:read",
    json!({ "type": "object", "properties": {
        "flow": { "type": "string", "maxLength": 64, "description": "The flow's id (dfl_…)." }
    }, "required": ["flow"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "flow")?;
        if !ids::valid(id) {
            return Err(OneError::not_found(format!("flow `{id}`")));
        }
        let detection = {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            store::get(&mut conn, cx.workspace, id, false)
                .await?
                .ok_or_else(|| OneError::not_found(format!("flow `{id}`")))?
                .detection
                .unwrap_or(Value::Null)
        };
        if detection["app_document"].is_object() {
            return Ok(json!({"flow":id, "targets":[], "app_document":detection["app_document"]}));
        }
        // The flow's recorded detection: the one its last plan read (a directory picked brings
        // its own kind and port).
        let needs = detect::Needs::of(&detection);
        // As the person who asks, so only the targets they may read (spec 044 / H23).
        let listed = ever_one_plugin_api::invoke(
            &deps.actions,
            &deps.tenancy,
            cx,
            "compute.targets.list",
            json!({ "scope": "all" }),
        )
        .await
        .map_err(|e| match e {
            // The list itself never answers "not found": the action is missing.
            OneError::NotFound(_) => {
                OneError::NotConfigured("no compute plugin here: there are no targets".into())
            }
            other => other,
        })?;
        let all = listed.as_array().map(Vec::as_slice).unwrap_or_default();
        // A target that does not build lacks the build only when the workspace has no builder
        // off its targets: another target that builds builds for itself only. The builders are
        // asked once, and only when this deploy is built.
        let elsewhere = if needs.build {
            detect::built_elsewhere(deps, cx.workspace).await
        } else {
            detect::OffTargets::No
        };
        let targets: Vec<Value> = all
            .iter()
            .map(|t| {
                let (notes, lacks): (Vec<Value>, Vec<Value>) =
                    detect::lacks(&t["capabilities"], needs, elsewhere)
                        .into_iter()
                        .partition(|i| i["ok"] == true);
                json!({
                    "id": t["id"],
                    "name": t["name"],
                    "kind": t["kind"],
                    "scope": t["scope"],
                    "health": t["health"],
                    "lacks": lacks,
                    "notes": notes,
                })
            })
            .collect();
        Ok(json!({ "flow": id, "targets": targets }))
    }
);

action!(
    List,
    "deploy-flow.list",
    "List the workspace's deploy flows, newest first, one page at a time. With `idempotency_key`, only the flow your own key answers while it is kept (what a create with it would replay); another account's key finds nothing.",
    "deploy-flow:read",
    json!({ "type": "object", "properties": {
        "status": { "type": "string", "enum": ["detected", "planned", "applying", "succeeded", "failed", "canceled"] },
        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "Page size (default 20)." },
        "cursor": { "type": "string", "maxLength": 64, "description": "The `next` of the previous page." },
        "idempotency_key": { "type": "string", "minLength": 1, "maxLength": crate::create::KEY_MAX,
                             "description": "Only the flow your own idempotency key answers (none, or one): a caller that lost a create's answer learns its flow without creating." }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let limit = input
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_LIMIT)
            .clamp(1, MAX_LIMIT);
        let cursor = input.get("cursor").and_then(Value::as_str);
        if cursor.is_some_and(|c| !ids::valid(c)) {
            return Err(errors::invalid("`cursor` is the `next` of a previous page"));
        }
        // A key is its caller's own: the flow it answers, as a
        // create's replay finds it, never another account's (an import that lost its create's
        // answer asks which flow its key made).
        if let Some(key) = input.get("idempotency_key").and_then(Value::as_str) {
            if cursor.is_some() {
                return Err(errors::invalid(
                    "`idempotency_key` answers one flow at most: no `cursor`",
                ));
            }
            let caller = account_of(&cx.principal)?;
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            let found =
                match store::by_idempotency_key(&mut conn, cx.workspace, &caller, key).await? {
                    Some(k) => store::get(&mut conn, cx.workspace, &k.flow, false).await?,
                    None => None,
                };
            let status = input.get("status").and_then(Value::as_str);
            let flows: Vec<Value> = found
                .iter()
                .filter(|f| status.is_none_or(|s| f.status == s))
                .map(store::Flow::summary)
                .collect();
            return Ok(json!({ "flows": flows, "next": null }));
        }
        let (flows, next) = store::list(
            &deps.pool,
            cx.workspace,
            input.get("status").and_then(Value::as_str),
            cursor,
            limit,
        )
        .await?;
        Ok(
            json!({ "flows": flows.iter().map(store::Flow::summary).collect::<Vec<_>>(), "next": next }),
        )
    }
);

action!(
    SearchPublic,
    "deploy-flow.search_public",
    "Search public repositories by name on a Git host (default: the first host that searches, GitHub first). Needs no connection.",
    "deploy-flow:read",
    json!({ "type": "object", "properties": {
        "query": { "type": "string", "minLength": 1, "maxLength": 100 },
        "host": { "type": "string", "minLength": 1, "maxLength": 64 },
        "page": { "type": "integer", "minimum": 1, "maximum": 10 }
    }, "required": ["query"], "additionalProperties": false }),
    |deps, cx, input| {
        rate(
            deps,
            cx,
            "search",
            deps.settings.search_per_minute,
            Reason::SearchRateLimited,
        )
        .await?;
        let page = input
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .unwrap_or(1);
        crate::search::run(
            deps,
            &ever_one_vcs_api::ReadCx {
                workspace: cx.workspace,
                principal: cx.principal.clone(),
            },
            required_str(&input, "query")?,
            input.get("host").and_then(Value::as_str),
            page,
        )
        .await
    }
);

action!(
    SearchHosts,
    "deploy-flow.search_hosts",
    "List the Git hosts here that search public repositories, in the order deploy-flow.search_public tries them without a host (GitHub first).",
    "deploy-flow:read",
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, _cx, _input| Ok(crate::search::searching(deps))
);

action!(
    Create,
    "deploy-flow.create",
    "Create what a confirmed plan says, as one durable program: give the same input as the plan, its plan_hash and the values of the variables it gives. Refused (nothing made) when the plan changed or a pre-flight blocker stands; with the same idempotency_key it answers the same flow. On a failed flow, { flow } alone retries it. Answers the flow to follow.",
    "deploy-flow:create",
    create_schema(),
    |deps, cx, input| {
        crate::create::create(deps, cx, input)
            .await
            .map_err(crate::create::Refusal::into_error)
    }
);

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document).
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(Detect(d())),
        Arc::new(PlanAction(d())),
        Arc::new(Create(d())),
        Arc::new(Get(d())),
        Arc::new(Targets(d())),
        Arc::new(List(d())),
        Arc::new(SearchPublic(d())),
        Arc::new(SearchHosts(d())),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_image_registry_api::{ImageRegistry, RegistryReader, RegistryReaders};
    use serde_json::{Value, json};

    use super::{merged_input, registries_of};
    use crate::detect::DetectInput;

    /// A reader that finds `docker.io`, whose lookup of `registry.example.com` fails, and that
    /// opens nothing.
    struct Failing;

    #[async_trait::async_trait]
    impl RegistryReader for Failing {
        async fn open(
            &self,
            _: WorkspaceId,
            registry: &str,
        ) -> Result<Arc<dyn ImageRegistry>, OneError> {
            Err(OneError::not_found(format!("registry {registry}")))
        }

        async fn open_by_host(
            &self,
            _: WorkspaceId,
            _: &str,
        ) -> Result<Option<Arc<dyn ImageRegistry>>, OneError> {
            Ok(None)
        }

        async fn has_host(&self, _: WorkspaceId, host: &str) -> Result<bool, OneError> {
            if host == "registry.example.com" {
                return Err(OneError::internal("the lookup timed out"));
            }
            Ok(host == "docker.io")
        }
    }

    /// A host whose registry lookup fails is `unchecked`, neither
    /// connected nor left out, so its tag is planned with a warning (`plan::stack`). A host the
    /// workspace has a registry for is connected, one it has none for is neither, and a detection
    /// of another kind asks nothing.
    #[tokio::test]
    async fn a_host_whose_registry_lookup_fails_is_unchecked() {
        let readers = RegistryReaders::new();
        readers.install(Arc::new(Failing)).unwrap();
        let ws = WorkspaceId::new();
        let stack = json!({ "kind": "stack", "services": [
            { "name": "worker", "image": "registry.example.com/acme/worker:1.4" },
            { "name": "db", "image": "postgres:17" },
            { "name": "cache", "image": "cache.example.com/redis:7" }
        ] });
        let registries = registries_of(&readers, ws, &stack).await;
        assert_eq!(
            registries.connected,
            BTreeSet::from(["docker.io".to_owned()])
        );
        assert_eq!(
            registries.unchecked,
            BTreeSet::from(["registry.example.com".to_owned()])
        );
        let mut app = stack.clone();
        app["kind"] = json!("app");
        let none = registries_of(&readers, ws, &app).await;
        assert!(
            none.connected.is_empty() && none.unchecked.is_empty(),
            "{none:?}"
        );
    }

    fn fields(v: Value) -> serde_json::Map<String, Value> {
        match v {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        }
    }

    /// Another directory, ref or connection drops the builder asked for what
    /// was there, unless it is asked again; the same root, a port or a target keeps it.
    #[test]
    fn another_directory_drops_the_builder_asked_for_the_old_one() {
        let stored = DetectInput {
            repository: "fake:acme/shop".into(),
            root: Some("apps/web".into()),
            builder: Some("static".into()),
            ..DetectInput::default()
        };
        let merged = |v: Value| merged_input(&stored, &fields(v)).unwrap();
        for moved in [
            json!({ "root": "apps/api" }),
            json!({ "ref": "release" }),
            json!({ "connection": "con_01" }),
        ] {
            assert_eq!(merged(moved.clone()).builder, None, "{moved}");
        }
        let again = merged(json!({ "root": "apps/api", "builder": "detect" }));
        assert_eq!(
            (again.root.as_deref(), again.builder.as_deref()),
            (Some("apps/api"), Some("detect"))
        );
        for kept in [
            json!({ "root": "apps/web" }),
            json!({ "port": 9000 }),
            json!({ "target": "tgt_01" }),
        ] {
            assert_eq!(
                merged(kept.clone()).builder.as_deref(),
                Some("static"),
                "{kept}"
            );
        }
    }

    /// The values given for a stack's ports are never stored, so a
    /// plan that detects again without them has none (its port takes the next source in
    /// order), and one that gives them detects again with them.
    #[test]
    fn a_plan_detects_again_with_the_port_values_it_gives_only() {
        let given: DetectInput = serde_json::from_value(json!({
            "repository": "fake:acme/shop",
            "port_values": { "WEB_PORT": "9100" },
        }))
        .unwrap();
        let stored: DetectInput =
            serde_json::from_value(serde_json::to_value(&given).unwrap()).unwrap();
        let none = format!("{:?}", DetectInput::default().port_values);
        let again = merged_input(&stored, &fields(json!({ "port": 9100 }))).unwrap();
        assert_eq!(format!("{:?}", again.port_values), none);
        let with = merged_input(
            &stored,
            &fields(json!({ "port_values": { "WEB_PORT": "9200" } })),
        )
        .unwrap();
        assert_eq!(format!("{:?}", with.port_values), r#"{"WEB_PORT"}"#);
        assert!(super::OVERRIDES.contains(&"port_values"));
    }

    /// A plan's and a create's schema say of each override field
    /// that `null` is left out and that only a new flow goes back to the detected value; detect's
    /// schema, which has no `flow`, says nothing of it. Of `port_values`, which a
    /// flow never keeps, they say a plan without them reads without them.
    #[test]
    fn the_override_fields_say_null_is_left_out() {
        for schema in [super::plan_schema(), super::create_schema()] {
            for key in super::OVERRIDES {
                let said = schema["properties"][key]["description"]
                    .as_str()
                    .unwrap_or_default();
                if key == "port_values" {
                    assert!(
                        said.ends_with(super::PORT_VALUES_NOTE)
                            && said.contains("reads without them")
                            && !said.contains("own stays"),
                        "{key}: {said}"
                    );
                } else {
                    assert!(
                        said.ends_with(super::OVERRIDE_NOTE) && said.contains("`null` is left out"),
                        "{key}: {said}"
                    );
                }
            }
        }
        let detect = super::detect_schema();
        for key in super::OVERRIDES {
            let said = detect["properties"][key]["description"].as_str().unwrap();
            assert!(!said.contains("`null`"), "{key}: {said}");
        }
    }

    /// MCP clients send every property, `null` for those left out, and the
    /// host's validator lets `null` through as absent. A plan of a flow reads it so: `null`
    /// overrides nothing (the stored port stays) and is no override to detect again for; and
    /// `port_values: null` is none, never refused.
    #[test]
    fn a_null_field_is_one_left_out_and_detects_nothing_again() {
        let stored: DetectInput = serde_json::from_value(json!({
            "repository": "fake:acme/shop",
            "port": 8080,
            "root": "web",
        }))
        .unwrap();
        let nulls = fields(json!({
            "port": null, "root": null, "port_values": null, "builder": null, "surface": null,
        }));
        let merged = merged_input(&stored, &nulls).unwrap();
        assert_eq!(merged, stored);
        let given = super::given(nulls);
        assert!(
            !given.keys().any(|k| super::OVERRIDES.contains(&k.as_str())),
            "{given:?}"
        );
        assert!(given.is_empty(), "{given:?}");
        let kept = super::given(fields(json!({ "port": 9100, "root": null })));
        assert_eq!(kept.keys().collect::<Vec<_>>(), ["port"]);
    }

    /// Agents, MCP and the API docs read a target's `notes` from this
    /// description, and a note can also say the build is not known while a builder is silent.
    #[test]
    fn the_targets_description_says_a_note_may_be_not_known() {
        use ever_one_plugin_api::Action as _;
        let said = super::Targets(None).description();
        assert!(
            said.contains(
                "`notes`: the build, done on the workspace's builders, or not known while a \
                 builder of the workspace does not answer"
            ),
            "{said}"
        );
    }
}
