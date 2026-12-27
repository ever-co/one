//! `deploy-flow.create` (spec 083 plan §6): apply a confirmed plan as one durable program.
//!
//! - It re-plans with the same input and refuses `plan_changed` (with the new plan) when the hash
//!   differs from the one the caller confirmed, and `plan_blocked` (with the findings) when any
//!   pre-flight finding is a blocker; then nothing is created.
//! - Given values (`values`, by name) are sealed into `pending_values` with the installation's
//!   key ring (associated data `deploy-flow:<dfl>:<name>`); exactly the plan's given variables,
//!   no more, no less.
//! - **One transaction**: under the flow's row lock the plan the caller
//!   confirmed is recorded and the flow turns `applying`, with its steps, its sealed values and
//!   its program. A re-plan that queued behind the create finds the flow taken; none lands
//!   between the plan and the start.
//! - **Whose flow**: a flow is its creator's: only the account that started it
//!   plans it again, creates it or retries it.
//! - **As whom**: the program acts as a bounded principal, never as the request: a run
//!   on the creator's behalf that no person is present for (`Principal::Workflow`, the flow's id
//!   as its workflow), holding at most the permissions the creator held at create and at most
//!   what their role grants at each step. The flow also keeps the credential that created it (an
//!   API key's id or a session's id, never a secret): when it ends, the next step is refused.
//! - `Idempotency-Key` (`idempotency_key`): a key answers the flow its create or retry started,
//!   for 30 days, to the same account and for the same request; another request is
//!   `idempotency_mismatch`, which names the flow the key answers and says whether it answers this
//!   same request (`same_request`). The key is claimed first in the create's transaction, so of two
//!   concurrent creates with one key the second answers the first's flow; a retry's key never
//!   replaces the create's. The request hash covers the input, the confirmed hash and the given
//!   values' names, never a value (a hash of a secret is not kept either).
//! - `create { flow }` on a `failed` flow is the retry: a new run of the program that skips what
//!   was made or reused and makes again what compensation took back.

use std::collections::BTreeMap;

use ever_one_core::{OneError, Principal};
use ever_one_plugin_api::ActionContext;
use ever_one_programs::StartOptions;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::actions::{Planned, creator_only};
use crate::detect::DetectInput;
use crate::errors::{self, Reason};
use crate::plan::Choices;
use crate::program::{CreateProgram, CreateState};
use crate::store::{self, Start};
use crate::{Deps, ids, plan};

/// The longest idempotency key.
pub(crate) const KEY_MAX: usize = 255;
/// The largest given value (a variable's largest).
pub(crate) const VALUE_MAX: usize = 65_536;
/// The most given values.
pub(crate) const VALUES_MAX: usize = 200;

/// Why a create refuses, with the document REST adds to its problem.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// Any other error.
    Error(OneError),
    /// The plan changed since it was confirmed: the new one.
    PlanChanged(Value),
    /// A pre-flight blocker stops it: the plan with its findings.
    Blocked(Value),
    /// The caller's idempotency key already answers another request of theirs: that request's flow,
    /// as a create answers it (`flow`, `status`, `poll`), and whether it answers this same request
    /// after all (`same_request`). A key is its caller's own, so this names only the caller's own
    /// flow.
    KeyUsed(Value),
}

impl From<OneError> for Refusal {
    fn from(e: OneError) -> Self {
        Self::Error(e)
    }
}

impl Refusal {
    /// The refusal as the workspace error the action layer carries.
    pub(crate) fn into_error(self) -> OneError {
        match self {
            Self::Error(e) => e,
            Self::PlanChanged(plan) => errors::refuse(
                Reason::PlanChanged,
                &format!(
                    "the plan changed since it was confirmed (plan_hash is now {}): review it, then create again",
                    plan["plan_hash"].as_str().unwrap_or("unknown")
                ),
            ),
            Self::Blocked(plan) => errors::refuse(
                Reason::PlanBlocked,
                &format!(
                    "nothing was created; blockers: {}",
                    blockers(&plan).join(", ")
                ),
            ),
            Self::KeyUsed(answered) => {
                let flow = answered["flow"].as_str().unwrap_or_default();
                let status = answered["status"].as_str().unwrap_or_default();
                let poll = answered["poll"].as_str().unwrap_or_default();
                // Whether that flow answers this same request.
                errors::refuse(
                    Reason::IdempotencyMismatch,
                    &if answered["same_request"] == true {
                        format!(
                            "this idempotency key already made your flow {flow} ({status}) for this same request: nothing else was created; read it at {poll}"
                        )
                    } else {
                        format!(
                            "you used this idempotency key for another request: it answers your flow {flow} ({status}); nothing was created: use another key (read that flow at {poll})"
                        )
                    },
                )
            }
        }
    }
}

/// The codes of a plan's blockers.
pub(crate) fn blockers(plan: &Value) -> Vec<String> {
    plan["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["level"] == "blocker")
        .filter_map(|f| f["code"].as_str().map(str::to_owned))
        .collect()
}

/// Why an assistant may not create (or retry) a flow.
const ASSISTANT_REFUSED: &str = "an assistant does not create a deploy flow: it has no session \
     whose end would stop the flow. Show the person the plan; confirm the create yourself \
     (deploy-flow.create with its plan_hash, from your session or key)";

/// The create input's own properties (the rest is the plan's input).
pub(crate) fn properties() -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "plan_hash": { "type": "string", "minLength": 64, "maxLength": 64,
            "description": "The plan_hash of the plan you confirmed (deploy-flow.plan answers it); required except to retry a failed flow." },
        "values": { "type": "object", "maxProperties": VALUES_MAX, "writeOnly": true,
            "additionalProperties": { "type": "string", "maxLength": VALUE_MAX },
            "description": "The values of the variables the plan gives (value_source given), by name. Sealed until the step that sets them; never shown again." },
        "idempotency_key": { "type": "string", "minLength": 1, "maxLength": KEY_MAX,
            "description": "Makes the create happen once (REST: the Idempotency-Key header): the same key answers the same flow, to you, for the same request." }
    }) else {
        return serde_json::Map::new();
    };
    map
}

/// The answer of a create.
fn answer(flow: &str, status: &str) -> Value {
    json!({ "flow": flow, "status": status, "poll": format!("/v1/deploy-flow/flows/{flow}") })
}

/// The request hash: the input, the confirmed hash and the given values' names. A stack's port
/// values (`port_values`) count by name as the given values do, never by value: the hash is kept
/// with an idempotency key for 30 days, and a port, under 17 bits, would be found again from it. A
/// request without them hashes as it did before them.
fn request_hash<'a>(
    input: &Value,
    confirmed: Option<&str>,
    names: impl Iterator<Item = &'a String>,
) -> String {
    let names: Vec<&String> = names.collect();
    let mut input = input.clone();
    let port_names: Vec<String> = input
        .as_object_mut()
        .and_then(|map| map.remove("port_values"))
        .as_ref()
        .and_then(Value::as_object)
        .map(|given| given.keys().cloned().collect())
        .unwrap_or_default();
    let mut doc = json!({ "input": input, "plan_hash": confirmed, "values": names });
    if !port_names.is_empty() {
        doc["port_values"] = json!(port_names);
    }
    hex::encode(Sha256::digest(plan::canonical(&doc).as_bytes()))
}

/// The names of the variables a plan's operations give a value at create time.
fn given_names(operations: &Value) -> Vec<String> {
    operations
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["op"] == "set_variable" && o["input"]["value"] == "${given}")
        .filter_map(|o| o["subject"].as_str().map(str::to_owned))
        .collect()
}

/// Checks the given values against the names that need one.
fn check_values(values: &BTreeMap<String, String>, needed: &[String]) -> Result<(), OneError> {
    let missing: Vec<&str> = needed
        .iter()
        .filter(|n| !values.contains_key(*n))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(errors::invalid(&format!(
            "a value is needed for: {}",
            missing.join(", ")
        )));
    }
    if let Some(extra) = values.keys().find(|n| !needed.contains(n)) {
        return Err(errors::invalid(&format!(
            "`{extra}` is not a variable this plan gives a value"
        )));
    }
    Ok(())
}

/// Seals each value under `deploy-flow:<flow>:<name>`.
fn seal(
    deps: &Deps,
    flow: &str,
    values: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, OneError> {
    values
        .iter()
        .map(|(name, value)| {
            deps.sealer
                .seal(value.as_bytes(), &format!("deploy-flow:{flow}:{name}"))
                .map(|sealed| (name.clone(), sealed))
                .map_err(|_| OneError::internal("a given value could not be sealed"))
        })
        .collect()
}

/// What identifies a request: the repository as its flow stored it
/// (resolved by the detection to `host:owner/name`), the ref, the root, the port, the connection,
/// the target, the builder asked for, and the choices (variables by name and where each value comes
/// from, never a value); and the connection the detection read the repository through (`through`;
/// `None`: read anonymously). Not the flow's id nor the confirmed plan hash, which differ between
/// two runs of one command (each detects a flow of its own, and a branch that moved changes the
/// plan, not the request); not `surface`, nor `host`, which a resolved repository already names.
///
/// `host:owner/name` names the provider, not its instance. Two
/// self-managed instances of one provider are two connections of the workspace, each with its own
/// address (`base_url`), and a repository named without a connection is read through the first of
/// them that finds it, strongest first (`sources` `reader.rs`, `locate_in`, the `candidates` of the
/// provider id); an anonymous read goes to the provider's own instance only. So the same
/// `owner/name` on two instances stores the same repository, and only the connection read through
/// tells them apart: it counts.
fn identity(mut detect: DetectInput, choices: &Choices, through: Option<&str>) -> String {
    detect.surface = None;
    detect.host = None;
    plan::canonical(&json!({ "detect": detect, "choices": choices, "through": through }))
}

/// The connection `flow`'s detection read its repository through; `None` when it was read
/// anonymously (or it is an image).
fn read_through(flow: &store::Flow) -> Option<&str> {
    flow.detection
        .as_ref()?
        .get("source")?
        .get("connection")?
        .as_str()
}

/// The identity of the request a flow's row stores: `{ detect, choices }` once planned, the
/// detect input alone before; read through the connection its detection used.
fn stored_identity(flow: &store::Flow) -> Option<String> {
    let input = &flow.input;
    let detect: DetectInput =
        serde_json::from_value(input.get("detect").unwrap_or(input).clone()).ok()?;
    let choices: Choices = match input.get("choices") {
        Some(choices) => serde_json::from_value(choices.clone()).ok()?,
        None => Choices::default(),
    };
    Some(identity(detect, &choices, read_through(flow)))
}

/// The identity of this create's request: the row of the flow it names (the caller's own), with
/// the detect fields it gives over it; and the choices it gives. A retry (`flow` alone) asks for
/// its flow's own request. `None` when it cannot be told, which is never the same request: a flow
/// that is not the caller's, an input that does not parse, and a request whose repository
/// is read again before the instance it reads is known: a create that names no flow, or detect
/// fields over a flow (they detect again), without naming the connection to read through.
async fn request_identity(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
    caller: &str,
) -> Result<Option<String>, OneError> {
    let Some(map) = input.as_object() else {
        return Ok(None);
    };
    // A field set to `null` is one left out, as a plan reads it.
    let pick = |keys: serde_json::Map<String, Value>| -> serde_json::Map<String, Value> {
        keys.keys()
            .filter_map(|k| {
                map.get(k)
                    .filter(|v| !v.is_null())
                    .map(|v| (k.clone(), v.clone()))
            })
            .collect()
    };
    let fields = pick(crate::detect::input_properties());
    let Ok(choices) =
        serde_json::from_value::<Choices>(Value::Object(pick(plan::choice_properties())))
    else {
        return Ok(None);
    };
    let Some(flow) = map.get("flow").and_then(Value::as_str) else {
        let Some(through) = fields.get("connection").and_then(Value::as_str) else {
            return Ok(None);
        };
        let through = through.to_owned();
        return Ok(serde_json::from_value::<DetectInput>(Value::Object(fields))
            .ok()
            .map(|detect| identity(detect, &choices, Some(&through))));
    };
    if !ids::valid(flow) {
        return Ok(None);
    }
    let row = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::get(&mut conn, cx.workspace, flow, false).await?
    };
    let Some(row) = row.filter(|r| r.created_by == caller) else {
        return Ok(None);
    };
    if map.len() == 1 {
        return Ok(stored_identity(&row));
    }
    let Some(mut detect) = row
        .input
        .get("detect")
        .unwrap_or(&row.input)
        .as_object()
        .cloned()
    else {
        return Ok(None);
    };
    let mut detects_again = false;
    for (key, value) in fields {
        if crate::actions::OVERRIDES.contains(&key.as_str()) {
            detect.insert(key, value);
            detects_again = true;
        } else if key != "surface" {
            // A create that names the repository beside a flow is refused anyway.
            return Ok(None);
        }
    }
    let through = if detects_again {
        // It detects again: through the connection it names (given now or stored), else not
        // known before it reads.
        let Some(named) = detect.get("connection").and_then(Value::as_str) else {
            return Ok(None);
        };
        Some(named.to_owned())
    } else {
        read_through(&row).map(str::to_owned)
    };
    Ok(serde_json::from_value::<DetectInput>(Value::Object(detect))
        .ok()
        .map(|detect| identity(detect, &choices, through.as_deref())))
}

/// The flow `caller`'s idempotency key answers: its answer, or a mismatch that names the flow the
/// key answers (a second run of the same command detects a new flow,
/// so its request hash differs; it learns which flow its key made) and says whether that flow
/// answers this same request (only then may a client follow it as this request's;
/// [`identity`] says what counts). A key is its caller's own (as
/// request keys are): another account's use of the same key neither answers nor
/// blocks this caller, and never learns this caller's flow.
async fn replay(
    deps: &Deps,
    cx: &ActionContext,
    key: &str,
    hash: &str,
    caller: &str,
    input: &Value,
) -> Result<Option<Value>, Refusal> {
    let found = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::by_idempotency_key(&mut conn, cx.workspace, caller, key).await?
    };
    match found {
        None => Ok(None),
        Some(k) if k.request_hash == hash => Ok(Some(answer(&k.flow, &k.status))),
        Some(k) => {
            let earlier = {
                let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
                store::get(&mut conn, cx.workspace, &k.flow, false).await?
            }
            .and_then(|row| stored_identity(&row));
            let this = request_identity(deps, cx, input, caller).await?;
            let mut answered = answer(&k.flow, &k.status);
            answered["same_request"] = json!(earlier.is_some() && earlier == this);
            Err(Refusal::KeyUsed(answered))
        }
    }
}

/// The permissions a flow's program holds: what its operations
/// need, a reused one's too (it is made again when it is gone, third pass), what the program
/// checks itself (the plan asked the person for both), and, when the creator
/// holds them, what `undo` clears the protection of the flow's own database with and the
/// connections' list a retry checks its connection against ([`plan::CONNECTION_READ`]); all within
/// what the creator holds (`held`). Placement whenever the plan makes a resource, with or without a
/// target (the environment's default placement).
fn needed_permissions(operations: &Value, held: impl IntoIterator<Item = String>) -> Vec<String> {
    let ops = operations.as_array().map(Vec::as_slice).unwrap_or_default();
    let places = plan::makes_resources(
        ops.iter()
            .map(|o| (o["action"].as_str(), o["reuse"] == true)),
    );
    let reuses = plan::reuses_connection(
        ops.iter()
            .map(|o| (o["op"].as_str().unwrap_or_default(), o["reuse"] == true)),
    );
    let mut needs: std::collections::BTreeSet<&str> = ops
        .iter()
        .filter_map(|o| o["permission"].as_str())
        .collect();
    for token in plan::program_needs(places, reuses) {
        needs.insert(token);
    }
    needs.insert(plan::UNDO_PROTECTED);
    needs.insert(plan::CONNECTION_READ);
    held.into_iter()
        .filter(|p| needs.contains(p.as_str()))
        .collect()
}

/// The principal the program of run `run` acts as, and the credential whose end stops it: the
/// creator's account, holding only what the plan's `operations` need; the credential names the
/// sign-in method a session met at create. A workflow run is bounded already: it keeps its own.
async fn bounded(
    deps: &Deps,
    cx: &ActionContext,
    flow: &str,
    run: u32,
    operations: &Value,
) -> Result<(Principal, Option<Value>), OneError> {
    if matches!(cx.principal, Principal::Workflow { .. }) {
        return Ok((cx.principal.clone(), None));
    }
    let account = cx.principal.account().ok_or_else(|| {
        OneError::forbidden("a deploy flow is started by a signed-in account or its key")
    })?;
    let permissions = deps
        .tenancy
        .effective_permissions(&cx.principal, cx.workspace)
        .await?
        .ok_or_else(|| OneError::not_found("workspace"))?;
    let sign_in_method = deps
        .tenancy
        .satisfied_method(&cx.principal, cx.workspace)
        .await?;
    // A flow outlives its request only on a credential whose end it can see (no
    // other principal starts one).
    let credential = match &cx.principal {
        Principal::ApiKey { key, .. } => json!({ "kind": "api_key", "id": key }),
        Principal::Account { session, .. } | Principal::WorkspaceSession { session, .. } => {
            json!({ "kind": "session", "id": session.to_string(), "method": sign_in_method })
        }
        _ => {
            return Err(OneError::forbidden(
                "a deploy flow is started from a signed-in session or an API key: confirm the create yourself",
            ));
        }
    };
    Ok((
        Principal::Workflow {
            on_behalf_of: account,
            workspace: cx.workspace,
            workflow: flow.to_owned(),
            run: format!("{flow}:{run}"),
            step: None,
            team_sso: cx.principal.team_sso(),
            sign_in_method,
            permissions: needed_permissions(operations, permissions),
        },
        Some(credential),
    ))
}

/// Starts the program of `run` in the caller's transaction; its id.
async fn start_program(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    cx: &ActionContext,
    flow: &str,
    run: u32,
    creator: &str,
) -> Result<String, OneError> {
    let engine = deps
        .starter
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("this build runs no programs".into()))?;
    let started = engine
        .start::<CreateProgram>(
            tx,
            Some(flow),
            &CreateState {
                flow: flow.to_owned(),
                run,
                ..CreateState::default()
            },
            StartOptions {
                workspace: Some(cx.workspace),
                created_by: Some(creator.to_owned()),
                on_conflict: None,
            },
        )
        .await?;
    Ok(started.id.to_string())
}

/// What a create (or a retry) writes in its one transaction.
struct Apply<'a> {
    flow: &'a str,
    /// A create's plan, recorded in the same transaction; `None` for a retry.
    plan: Option<&'a Planned>,
    /// The plan's operations (what the bounded principal may need).
    operations: &'a Value,
    run: u32,
    key: Option<&'a str>,
    hash: &'a str,
    /// The create's input without its values, key and hash: what a create that claimed the same
    /// key meanwhile is compared with.
    request: &'a Value,
    sealed: Vec<(String, String)>,
    creator: &'a str,
    audit: Value,
}

/// The flow `applying` as the bounded principal, with the plan the caller confirmed, its steps,
/// its sealed values and its program, at once.
#[allow(
    clippy::too_many_lines,
    reason = "claim, lock, record, start, steps, values, program, events: one transaction"
)]
async fn apply(deps: &Deps, cx: &ActionContext, a: Apply<'_>) -> Result<Value, Refusal> {
    let (principal, credential) = bounded(deps, cx, a.flow, a.run, a.operations).await?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // The key first: a concurrent create with the same key waits here, then answers this flow.
    if let Some(key) = a.key
        && !store::claim_idempotency_key(&mut tx, cx.workspace, key, a.flow, a.hash, a.creator)
            .await?
    {
        drop(tx);
        return replay(deps, cx, key, a.hash, a.creator, a.request)
            .await?
            .ok_or_else(|| OneError::internal("an idempotency key vanished").into());
    }
    let row = store::get(&mut tx, cx.workspace, a.flow, true)
        .await?
        .ok_or_else(|| OneError::not_found(format!("flow `{}`", a.flow)))?;
    creator_only(&row, a.creator)?;
    let from = if let Some(planned) = a.plan {
        // Under the row's lock: the plan the caller confirmed is the one that starts.
        crate::actions::record_plan(&mut tx, cx, planned).await?;
        "planned"
    } else {
        "failed"
    };
    let run = i32::try_from(a.run).unwrap_or(i32::MAX);
    let started = store::start(
        &mut tx,
        cx.workspace,
        a.flow,
        &Start {
            principal: &principal,
            credential: credential.as_ref(),
            run,
            from,
        },
    )
    .await?;
    if !started {
        return Err(errors::refuse(Reason::FlowState, "the flow was created meanwhile").into());
    }
    match a.plan {
        Some(planned) => {
            store::insert_steps(&mut tx, cx.workspace, a.flow, &planned.steps()).await?;
        }
        None => store::reset_steps(&mut tx, cx.workspace, a.flow).await?,
    }
    for (name, sealed) in &a.sealed {
        store::insert_pending(&mut tx, cx.workspace, a.flow, name, sealed).await?;
    }
    let program = start_program(deps, &mut tx, cx, a.flow, a.run, a.creator).await?;
    store::set_program(&mut tx, cx.workspace, a.flow, &program).await?;
    store::publish(
        &mut tx,
        cx.workspace,
        store::STARTED,
        store::event(a.flow, "applying"),
    )
    .await?;
    let mut audit = a.audit;
    audit["program"] = json!(program);
    audit["run"] = json!(a.run);
    let action = if a.plan.is_some() {
        "deploy-flow.create"
    } else {
        "deploy-flow.retry"
    };
    store::audit(&mut tx, &cx.principal, cx.workspace, action, a.flow, audit).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(answer(a.flow, "applying"))
}

/// `deploy-flow.create`.
///
/// # Errors
/// [`Refusal::PlanChanged`], [`Refusal::Blocked`], or the error of the step that refused.
#[allow(
    clippy::too_many_lines,
    reason = "read, replay, retry, re-plan, check, seal, apply: one create, in order"
)]
pub(crate) async fn create(
    deps: &Deps,
    cx: &ActionContext,
    mut input: Value,
) -> Result<Value, Refusal> {
    // The assistant's principal carries no session at the action
    // layer, so a flow it started would have no credential whose end stops it (constitution IX:
    // what an assistant starts ends with the conversation's session). It plans; the person
    // confirms the create (or a retry) themselves.
    if matches!(cx.principal, Principal::Assistant { .. }) {
        return Err(OneError::forbidden(ASSISTANT_REFUSED).into());
    }
    let creator = crate::actions::account_of(&cx.principal)?;
    let map = input
        .as_object_mut()
        .ok_or_else(|| errors::invalid("the input is an object"))?;
    // `null` is no values, as the host's validator reads it.
    let values: BTreeMap<String, String> = map
        .remove("values")
        .filter(|v| !v.is_null())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| errors::invalid(&format!("`values`: {e}")))?
        .unwrap_or_default();
    let key = map
        .remove("idempotency_key")
        .and_then(|k| k.as_str().map(str::to_owned));
    let confirmed = map
        .remove("plan_hash")
        .and_then(|h| h.as_str().map(str::to_owned));
    if values.len() > VALUES_MAX
        || values
            .iter()
            .any(|(n, v)| !plan::valid_variable_name(n) || v.len() > VALUE_MAX)
    {
        return Err(errors::invalid(&format!(
            "`values` are at most {VALUES_MAX} variables by name, each at most 64 KiB"
        ))
        .into());
    }
    if let Some(k) = &key
        && (k.is_empty() || k.len() > KEY_MAX || !k.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err(
            errors::invalid("the idempotency key is 1 to 255 visible ASCII characters").into(),
        );
    }
    let hash = request_hash(&input, confirmed.as_deref(), values.keys());
    if let Some(k) = &key
        && let Some(answered) = replay(deps, cx, k, &hash, &creator, &input).await?
    {
        return Ok(answered);
    }
    // A retry: `{ flow }` alone (with the values a retry still needs) on a failed flow.
    if let Some(flow) = input.get("flow").and_then(Value::as_str)
        && input.as_object().is_some_and(|m| m.len() == 1)
        && ids::valid(flow)
    {
        let row = {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            store::get(&mut conn, cx.workspace, flow, false).await?
        }
        .ok_or_else(|| OneError::not_found(format!("flow `{flow}`")))?;
        if row.status == "failed" {
            creator_only(&row, &creator)?;
            return retry(deps, cx, &row, &values, key.as_deref(), &hash, &creator).await;
        }
    }
    let Some(confirmed) = confirmed else {
        return Err(errors::invalid(
            "`plan_hash` is required: create the plan you confirmed (deploy-flow.plan answers it)",
        )
        .into());
    };
    let request = input.clone();
    let planned = crate::actions::compute_plan(deps, cx, input).await?;
    if planned.doc["plan_hash"].as_str() != Some(confirmed.as_str())
        || planned.doc["blocked"] == true
    {
        // The new plan is recorded (as a plan is), so the person reviews what changed.
        crate::actions::record(deps, cx, &planned).await?;
        return Err(
            if planned.doc["blocked"] == true
                && planned.doc["plan_hash"].as_str() == Some(confirmed.as_str())
            {
                Refusal::Blocked(planned.doc)
            } else {
                Refusal::PlanChanged(planned.doc)
            },
        );
    }
    let flow = planned.id.clone();
    check_values(&values, &given_names(&planned.doc["operations"]))?;
    let sealed = seal(deps, &flow, &values)?;
    let operations = planned.steps().len();
    apply(
        deps,
        cx,
        Apply {
            flow: &flow,
            plan: Some(&planned),
            operations: &planned.doc["operations"],
            run: 1,
            key: key.as_deref(),
            hash: &hash,
            request: &request,
            sealed,
            creator: &creator,
            audit: json!({ "plan_hash": confirmed, "operations": operations,
                           "values": values.keys().collect::<Vec<_>>() }),
        },
    )
    .await
}

/// The retry of a failed flow: its stored plan, run again from what is not made.
async fn retry(
    deps: &Deps,
    cx: &ActionContext,
    row: &store::Flow,
    values: &BTreeMap<String, String>,
    key: Option<&str>,
    hash: &str,
    creator: &str,
) -> Result<Value, Refusal> {
    let plan = row
        .plan
        .as_ref()
        .ok_or_else(|| errors::refuse(Reason::FlowState, "the flow has no plan"))?;
    let made: Vec<i32> = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::step_rows(&mut conn, cx.workspace, &row.id)
            .await?
            .into_iter()
            .filter(|r| matches!(r.state.as_str(), "done" | "reused" | "skipped"))
            .map(|r| r.seq)
            .collect()
    };
    let needed: Vec<String> = plan["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| {
            o["seq"]
                .as_i64()
                .and_then(|s| i32::try_from(s).ok())
                .is_none_or(|s| !made.contains(&s))
        })
        .filter(|o| o["op"] == "set_variable" && o["input"]["value"] == "${given}")
        .filter_map(|o| o["subject"].as_str().map(str::to_owned))
        .collect();
    check_values(values, &needed)?;
    let sealed = seal(deps, &row.id, values)?;
    let run = u32::try_from(row.run).unwrap_or(0).saturating_add(1);
    apply(
        deps,
        cx,
        Apply {
            flow: &row.id,
            plan: None,
            operations: &plan["operations"],
            run,
            key,
            hash,
            request: &json!({ "flow": row.id }),
            sealed,
            creator,
            audit: json!({ "plan_hash": row.plan_hash, "values": values.keys().collect::<Vec<_>>() }),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{check_values, given_names, needed_permissions, request_hash};

    /// A create's identity never holds the values given for a
    /// stack's ports, which are never serialized: with them or without, it is the same.
    #[test]
    fn the_identity_holds_no_port_values() {
        let input = |v: serde_json::Value| -> crate::detect::DetectInput {
            serde_json::from_value(v).unwrap()
        };
        let with = input(json!({
            "repository": "fake:acme/shop",
            "port_values": { "WEB_PORT": "port-value-0x67" },
        }));
        let without = input(json!({ "repository": "fake:acme/shop" }));
        let choices = crate::plan::Choices::default();
        let identity = super::identity(with, &choices, None);
        assert_eq!(identity, super::identity(without, &choices, None));
        assert!(
            !identity.contains("0x67") && !identity.contains("port_values"),
            "{identity}"
        );
    }

    /// The run holds `compute:read` whenever its plan makes
    /// a resource, with or without a target (without one, `resources.create` places it on the
    /// environment's default placement), within what the creator holds and never a permission
    /// the plan does not need. The control: a plan that makes no resource holds no placement.
    #[test]
    fn the_run_holds_placement_whenever_its_plan_makes_a_resource() {
        let held = || {
            [
                "compute:read",
                "resources:write",
                "secrets:manage",
                "sources:read",
            ]
            .map(str::to_owned)
        };
        let unplaced = json!([{ "op": "create_database", "action": "resources.create",
            "permission": "resources:write", "reuse": false,
            "input": { "kind": "database", "name": "shop-db", "spec": {} } }]);
        let got = needed_permissions(&unplaced, held());
        assert!(got.iter().any(|p| p == "compute:read"), "{got:?}");
        assert!(!got.iter().any(|p| p == "secrets:manage"), "{got:?}");
        let none = json!([{ "op": "create_project", "action": "projects.create",
            "permission": "projects:create", "reuse": false, "input": { "name": "shop" } }]);
        let got = needed_permissions(&none, held());
        assert!(
            !got.iter().any(|p| p == "compute:read"),
            "the control: {got:?}"
        );
    }

    #[test]
    fn the_request_hash_covers_names_never_values() {
        let input = json!({ "flow": "dfl_1" });
        let names = ["SECRET".to_owned()];
        let a = request_hash(&input, Some("h"), names.iter());
        assert_eq!(a, request_hash(&input, Some("h"), names.iter()));
        assert_ne!(a, request_hash(&input, Some("other"), names.iter()));
        assert_ne!(a, request_hash(&input, Some("h"), [].iter()));
    }

    /// A stack's port values count in the request hash by name, never by
    /// value, as the given values do: the hash is kept with an idempotency key, and a port would
    /// be found again from it. One value or another hashes the same, other names do not, and
    /// none (absent or `null`) hashes as a request from before them did.
    #[test]
    fn the_request_hash_covers_port_names_never_port_values() {
        use sha2::Digest as _;
        let names = ["SECRET".to_owned()];
        let hash = |port_values: serde_json::Value| {
            let mut input = json!({ "flow": "dfl_1", "plan_hash": "h" });
            input["port_values"] = port_values;
            request_hash(&input, Some("h"), names.iter())
        };
        let a = hash(json!({ "WEB_PORT": "9123", "DECOY": "port-value-0x68" }));
        assert_eq!(
            a,
            hash(json!({ "WEB_PORT": "9124", "DECOY": "port-value-0x69" }))
        );
        assert_ne!(a, hash(json!({ "WEB_PORT": "9123" })));
        assert_ne!(a, hash(json!({ "ADMIN_PORT": "9123", "DECOY": "x" })));
        let before = request_hash(
            &json!({ "flow": "dfl_1", "plan_hash": "h" }),
            Some("h"),
            names.iter(),
        );
        assert_eq!(hash(json!(null)), before);
        assert_eq!(hash(json!({})), before);
        // Not the hash of the input as it came, values and all.
        let valued = hex::encode(sha2::Sha256::digest(
            crate::plan::canonical(&json!({
                "input": { "flow": "dfl_1", "plan_hash": "h",
                           "port_values": { "WEB_PORT": "9123", "DECOY": "port-value-0x68" } },
                "plan_hash": "h",
                "values": ["SECRET"],
            }))
            .as_bytes(),
        ));
        assert_ne!(a, valued);
    }

    #[test]
    fn exactly_the_given_variables_take_a_value() {
        let ops = json!([
            { "op": "set_variable", "subject": "SECRET", "input": { "value": "${given}" } },
            { "op": "set_variable", "subject": "GEN", "input": { "generator": {} } }
        ]);
        let needed = given_names(&ops);
        assert_eq!(needed, ["SECRET"]);
        let mut values = BTreeMap::new();
        assert!(check_values(&values, &needed).is_err(), "missing");
        values.insert("SECRET".to_owned(), "v".to_owned());
        assert!(check_values(&values, &needed).is_ok());
        values.insert("GEN".to_owned(), "v".to_owned());
        assert!(
            check_values(&values, &needed).is_err(),
            "not given by the plan"
        );
    }
}
