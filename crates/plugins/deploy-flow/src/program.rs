//! The create program `deploy-flow.create` (spec 083 plan §6): the plan's operations applied one
//! label at a time, `connection` → `project` → `environment` → `database` → `resources` →
//! `variables` → `domain` → `trigger` → `deploy` → `follow`, on behalf of the person who pressed
//! create.
//!
//! - **Who acts.** Every step invokes its action as the flow's stored principal, written at create:
//!   a run on the creator's behalf (`Principal::Workflow`, the flow as its workflow), holding at
//!   most the permissions they held at create, only those the plan's operations and the program's
//!   own reads need, and at most what their role grants now, checked for every operation (decision
//!   12). Nobody is present (`started_by_person()` false): no step reaches the person's own Git
//!   token or job identity, and the deploy's trigger is `api`, the run named in its detail. The key
//!   or session that pressed create must still be live at each applying step and at the deploy
//!   ([`Ports::alive`]): a key not paused nor restricted to some scopes since create, a session
//!   that still satisfies the sign-in method it was created with (signed in with it, or an
//!   unexpired proof of it).
//! - **Exactly once.** A step makes its calls before it writes. Each create carries the request key
//!   `<dfl>:<run>:<seq>`, so a step run again after a crash answers the object it made; variables
//!   are set by name (an upsert); the deploy carries `<dfl>:<run>:deploy`. A given value is read
//!   from `pending_values`, opened, sent, and its row deleted in the step's transaction; it is in
//!   no program state, event or log.
//! - **Compensation** (`undo`, also on cancel): only when the failure came before `deploy`; in
//!   reverse order it removes what this flow made (never what it reused): resources (no export:
//!   they never ran) unless a deployment the flow did not start uses one, the environment, the
//!   project when it holds nothing else. The workspace's public connection (kind `none`) always
//!   stays (other flows reuse it; it holds no credential); one of
//!   another kind holds a credential and is taken back. A retry resolves a
//!   connection that is gone since again. Removal runs as the creator without the action's
//!   delete permission (it takes back only the flow's own objects); clearing the protection of
//!   the flow's own database still needs `resources:delete`, which the resources plugin checks.
//!   What it keeps, and why, is on the flow's result (`kept`), and on the object's step but for
//!   the connection. From `deploy` on, nothing is removed; the flow ends `failed` with its
//!   diagnosis and can be retried (`deploy-flow.create { flow }`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_deploy_api::pipeline::{
    DeployOptions, DeployOrder, DeploySource, DeployTrigger, Requested,
};
use ever_one_preflight_api::{Explanation, FailureFacts};
use ever_one_programs::{Flow as Next, Program, Spec, StepCx, StepError, StepResult};
use ever_one_tenancy::KeyStanding;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::store::{self, StepRow, StepWrite};

/// The program's kind.
pub const KIND: &str = "deploy-flow.create";

/// How long `follow` waits for the first deployment.
pub const FOLLOW_DEADLINE: Duration = Duration::from_mins(45);

/// How often `follow` looks.
pub const FOLLOW_POLL: Duration = Duration::from_secs(5);

/// The labels that apply operations, in order, with the operation types each applies.
const APPLY: &[(&str, &[&str], &str)] = &[
    ("connection", &["ensure_connection"], "project"),
    ("project", &["create_project"], "environment"),
    ("environment", &["create_environment"], "database"),
    ("database", &["create_database"], "resources"),
    ("resources", &["create_resource"], "variables"),
    ("variables", &["set_variable"], "domain"),
    ("domain", &["bind_domain"], "trigger"),
    ("trigger", &["register_trigger"], "deploy"),
];

/// The operations that make an object, and so carry a request key.
const CREATES: &[&str] = &[
    "ensure_connection",
    "create_project",
    "create_environment",
    "create_database",
    "create_resource",
];

/// What the program remembers between steps: references only, never a value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateState {
    /// The flow (`dfl_…`).
    pub flow: String,
    /// Which run of the flow this is (1 for the first create, then one more per retry).
    pub run: u32,
    /// The deploy began: from here on nothing is removed.
    #[serde(default)]
    pub deploy_started: bool,
    /// The deployment it started (`dpl_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<String>,
    /// The deployment's program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// Until when `follow` waits (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_until: Option<i64>,
    /// Why the deployment failed, for `diagnose`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

/// Where a deployment stands, as `follow` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployProgress {
    /// Still going.
    Running,
    /// Live: the release it rolled out.
    Done {
        /// `rel_…`, when the pipeline reports it.
        release: Option<String>,
    },
    /// It did not go live, in words for a person.
    Failed(String),
}

/// What the program reaches outside its own tables. The plugin's [`Live`] goes through the action
/// layer, the `Sealer`, the `DeployRequests` slot, the program engine and the `Explainers`; a
/// test gives a world of its own.
#[async_trait]
pub trait Ports: Send + Sync + 'static {
    /// Runs the action `name` as `principal` in `workspace`. `checked`: the principal's
    /// permission is checked first (every applying step); `false` only for `undo`, which takes
    /// back the flow's own objects.
    ///
    /// # Errors
    /// The action's, or its refusal.
    async fn invoke(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        name: &str,
        input: Value,
        checked: bool,
    ) -> Result<Value, OneError>;

    /// Whether `principal` holds `permission` in `workspace`.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] when it does not.
    async fn authorize(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> Result<(), OneError>;

    /// Opens a sealed pending value.
    ///
    /// # Errors
    /// When it does not open with `aad`.
    fn open(&self, sealed: &str, aad: &str) -> Result<String, OneError>;

    /// Starts a deployment.
    ///
    /// # Errors
    /// The pipeline's.
    async fn deploy(&self, order: DeployOrder) -> Result<Requested, OneError>;

    /// Where the deployment program `program` stands, read on `conn`.
    ///
    /// # Errors
    /// Storage failures.
    async fn progress(
        &self,
        conn: &mut PgConnection,
        program: &str,
    ) -> Result<DeployProgress, OneError>;

    /// What a failure was, from the installed explainers.
    async fn explain(&self, facts: &FailureFacts) -> Option<Explanation>;

    /// The commit `source`'s ref names now (`{ host, repo, connection, ref }`, the plan's
    /// source), read as `principal`; `None` when the repository cannot tell.
    ///
    /// # Errors
    /// The host's failures.
    async fn head(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        source: &Value,
    ) -> Result<Option<String>, OneError>;

    /// Whether the credential that created the flow (`{ kind: api_key | session, id }`) is still
    /// live; `None` (a workflow run's flow, or a flow from before the credential was kept) is.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] when it was revoked or has ended; storage failures.
    async fn alive(&self, credential: Option<&Value>) -> Result<(), OneError> {
        let _ = credential;
        Ok(())
    }
}

/// The program.
pub struct CreateProgram {
    ports: Arc<dyn Ports>,
}

impl CreateProgram {
    /// The program over `ports`.
    #[must_use]
    pub fn new(ports: Arc<dyn Ports>) -> Self {
        Self { ports }
    }
}

const SPEC: Spec = Spec {
    start: "connection",
    on_fail: Some("undo"),
    on_cancel: Some("cancel"),
    max_attempts: 8,
    hard_deadline: Some(Duration::from_hours(2)),
    ..Spec::DEFAULT
};

/// One operation of the stored plan.
#[derive(Debug, Clone, Deserialize)]
struct PlanOp {
    seq: i32,
    op: String,
    subject: String,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    reuse: bool,
    /// The operations it builds on (their seqs): when `undo` takes one back, this one is undone
    /// too, so a retry applies it again on what it makes anew.
    #[serde(default)]
    after: Vec<i32>,
}

/// What the flow's earlier steps made.
#[derive(Debug, Default)]
struct Made {
    connection: Option<String>,
    project: Option<String>,
    project_slug: Option<String>,
    environment: Option<String>,
    database: Option<String>,
    resource: Option<String>,
}

/// The kind of the connection a step made, which the step holds (a flow an older version made
/// holds none, and `undo` then reads it).
fn kind_of(row: &StepRow) -> Option<&str> {
    row.detail["kind"].as_str().filter(|k| !k.is_empty())
}

fn made_of(rows: &[StepRow]) -> Made {
    let mut made = Made::default();
    for row in rows
        .iter()
        .filter(|r| matches!(r.state.as_str(), "done" | "reused"))
    {
        let id = row.object_id.clone();
        match row.op.as_str() {
            "ensure_connection" => made.connection = id,
            "create_project" => {
                made.project = id;
                made.project_slug = row.detail["slug"].as_str().map(str::to_owned);
            }
            "create_environment" => made.environment = id,
            "create_database" => made.database = id,
            "create_resource" => made.resource = id,
            _ => {}
        }
    }
    made
}

/// `value` with the plan's placeholders filled from what earlier steps made.
fn resolve(
    value: &Value,
    made: &Made,
    flow: &str,
    given: Option<&str>,
) -> Result<Value, StepError> {
    Ok(match value {
        Value::String(s) => {
            let filled = match s.as_str() {
                "${connection}" => made.connection.clone(),
                "${project}" => made.project_slug.clone(),
                "${resource}" => made.resource.clone(),
                "${flow}" => Some(flow.to_owned()),
                "${given}" => given.map(str::to_owned),
                _ => return Ok(Value::String(s.clone())),
            };
            Value::String(filled.ok_or_else(|| {
                StepError::permanent(format!("`{s}` was not made by an earlier step"))
            })?)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| resolve(v, made, flow, given))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), resolve(v, made, flow, given)?)))
                .collect::<Result<_, StepError>>()?,
        ),
        other => other.clone(),
    })
}

/// Whether an action's error may pass if the step runs again: an upstream failure, a limit, or a
/// conflict without a code (a row locked). A conflict that names its reason (`name-taken: …`,
/// `not-placed: …`) will not pass by waiting, so the flow fails now and says it.
fn transient(e: &OneError) -> bool {
    match e {
        OneError::Upstream { .. } | OneError::TooMany(_) => true,
        OneError::Conflict(message) => !message.split_once(':').is_some_and(|(code, _)| {
            code.starts_with(|c: char| c.is_ascii_lowercase())
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        }),
        _ => false,
    }
}

/// What a flow-level failure says: the operation and the action's own words (never a value).
fn failure_of(op: &PlanOp, e: &OneError) -> String {
    format!("{} `{}`: {e}", op.op, op.subject)
}

/// Writes a step of `label` and its event, in the step's transaction.
async fn record_step(
    cx: &mut StepCx<'_>,
    workspace: WorkspaceId,
    flow: &str,
    label: &str,
    write: &StepWrite,
) -> Result<(), StepError> {
    let tx = cx.tx().await?;
    store::write_step(tx, workspace, flow, write).await?;
    store::publish(
        tx,
        workspace,
        store::STEP,
        store::step_event(flow, label, write),
    )
    .await?;
    Ok(())
}

/// An error before an operation's call: a permanent one fails the operation with its reason
/// written on its step, as a refused action does; a transient one runs the step again.
fn before_call(op: &PlanOp, e: StepError) -> Result<(StepWrite, String), StepError> {
    match e {
        StepError::Permanent(why) => {
            let why = format!("{} `{}`: {why}", op.op, op.subject);
            Ok((StepWrite::new(op.seq, "failed").error(&why), why))
        }
        other => Err(other),
    }
}

/// Whether the flow reached its deploy, from what is stored (the step marked `requested` before
/// the pipeline was asked, its deployment, or its refusal), not from a state an exhausted step
/// never kept. From there on nothing the flow made is removed (plan §6).
fn deploy_began(state: &CreateState, rows: &[StepRow]) -> bool {
    state.deploy_started
        || rows.iter().any(|r| {
            r.op == "deploy"
                && (r.object_id.is_some()
                    || matches!(r.state.as_str(), "running" | "done" | "failed")
                    || r.detail.get("requested").is_some())
        })
}

/// The deploy's trigger: a person (or their key) asked; a workflow run is a run.
fn trigger_of(principal: &Principal) -> DeployTrigger {
    match principal {
        Principal::Account { .. } | Principal::WorkspaceSession { .. } => DeployTrigger::Manual,
        _ => DeployTrigger::Api,
    }
}

/// The flow a step works on.
struct Ctx {
    flow: store::Flow,
    principal: Principal,
    workspace: WorkspaceId,
    ops: Vec<PlanOp>,
    rows: Vec<StepRow>,
}

impl CreateProgram {
    async fn load(cx: &StepCx<'_>, state: &CreateState) -> Result<Ctx, StepError> {
        let workspace = cx
            .workspace()
            .ok_or_else(|| StepError::permanent("the create program has no workspace"))?;
        let mut conn = cx.pool().acquire().await.map_err(store::pg)?;
        let flow = store::get(&mut conn, workspace, &state.flow, false)
            .await?
            .ok_or_else(|| StepError::permanent(format!("flow `{}` is gone", state.flow)))?;
        let principal: Principal = serde_json::from_value(flow.principal.clone())
            .map_err(|e| StepError::permanent(format!("the flow's principal: {e}")))?;
        let ops: Vec<PlanOp> = flow
            .plan
            .as_ref()
            .and_then(|p| p.get("operations").cloned())
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| StepError::permanent(format!("the flow's plan: {e}")))?
            .unwrap_or_default();
        let rows = store::step_rows(&mut conn, workspace, &state.flow).await?;
        Ok(Ctx {
            flow,
            principal,
            workspace,
            ops,
            rows,
        })
    }

    /// The workspace's public connection of `host`, if it has one (a reused operation).
    async fn public_connection(&self, x: &Ctx, host: &str) -> Result<Option<String>, StepError> {
        let list = self
            .ports
            .invoke(
                &x.principal,
                x.workspace,
                "sources.connections",
                json!({}),
                true,
            )
            .await?;
        Ok(list.as_array().and_then(|l| {
            l.iter()
                .find(|c| c["host"] == host && c["kind"] == "none" && c["status"] == "ok")
                .and_then(|c| c["id"].as_str().map(str::to_owned))
        }))
    }

    /// Forgets a connection this flow made or reused that is gone since (disconnected by a member
    /// meanwhile, or removed by an earlier build whose `undo` still took connections back), so
    /// the step resolves it again, reused or made anew. A list that
    /// fails for a while is tried again; one it may not read changes nothing: the operations
    /// that use the connection say what fails.
    async fn forget_gone_connections(&self, x: &mut Ctx) -> Result<(), StepError> {
        let held: Vec<(i32, String)> = x
            .rows
            .iter()
            .filter(|r| {
                r.op == "ensure_connection" && matches!(r.state.as_str(), "done" | "reused")
            })
            .filter_map(|r| r.object_id.clone().map(|id| (r.seq, id)))
            .collect();
        if held.is_empty() {
            return Ok(());
        }
        let list = match self
            .ports
            .invoke(
                &x.principal,
                x.workspace,
                "sources.connections",
                json!({}),
                true,
            )
            .await
        {
            Ok(list) => list,
            Err(e) if transient(&e) => return Err(StepError::Transient(e.to_string())),
            Err(_) => return Ok(()),
        };
        let live = |id: &str| {
            list.as_array()
                .is_some_and(|l| l.iter().any(|c| c["id"].as_str() == Some(id)))
        };
        let gone: Vec<i32> = held
            .into_iter()
            .filter(|(_, id)| !live(id))
            .map(|(seq, _)| seq)
            .collect();
        x.rows.retain(|r| !gone.contains(&r.seq));
        Ok(())
    }

    /// The kind of each of the workspace's connections, by id (`none` for a public one).
    async fn connection_kinds(&self, x: &Ctx) -> Result<BTreeMap<String, String>, OneError> {
        let list = self
            .ports
            .invoke(
                &x.principal,
                x.workspace,
                "sources.connections",
                json!({}),
                false,
            )
            .await?;
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| Some((c["id"].as_str()?.to_owned(), c["kind"].as_str()?.to_owned())))
            .collect())
    }

    /// Whether a deployment the flow did not start (or a build) uses `resource`: `undo` runs only
    /// before the flow's own deploy, so any is someone else's, and the resource stays.
    async fn deployed_elsewhere(&self, x: &Ctx, resource: &str) -> Result<bool, OneError> {
        let list = self
            .ports
            .invoke(
                &x.principal,
                x.workspace,
                "programs.list",
                json!({ "subject": resource, "limit": 50 }),
                false,
            )
            .await?;
        Ok(list.as_array().is_some_and(|l| {
            l.iter().any(|p| {
                p["kind"]
                    .as_str()
                    .is_some_and(|k| k.starts_with("deployments.") || k.starts_with("builds."))
            })
        }))
    }

    /// Applies the operations of `kinds` that have not run yet; `next` after them.
    #[allow(
        clippy::too_many_lines,
        reason = "skip, reuse, resolve, call, record: one operation after another"
    )]
    async fn apply(
        &self,
        cx: &mut StepCx<'_>,
        state: &CreateState,
        label: &str,
        kinds: &[&str],
        next: &'static str,
    ) -> StepResult {
        let mut x = Self::load(cx, state).await?;
        // The key or session that pressed create, still live: when it
        // ended, the first operation left is refused and the flow fails (`undo` takes back what
        // it made).
        let ended = match self.ports.alive(x.flow.credential.as_ref()).await {
            Ok(()) => None,
            Err(e) if transient(&e) => return Err(StepError::Transient(e.to_string())),
            Err(e) => Some(e),
        };
        if ended.is_none() && kinds.contains(&"ensure_connection") {
            self.forget_gone_connections(&mut x).await?;
        }
        let todo: Vec<PlanOp> = x
            .ops
            .iter()
            .filter(|o| kinds.contains(&o.op.as_str()))
            .filter(|o| {
                x.rows
                    .iter()
                    .find(|r| r.seq == o.seq)
                    .is_none_or(|r| !matches!(r.state.as_str(), "done" | "reused" | "skipped"))
            })
            .cloned()
            .collect();
        if todo.is_empty() {
            return Ok(Next::next(next));
        }
        let pending: BTreeMap<String, String> = if kinds.contains(&"set_variable") {
            let mut conn = cx.pool().acquire().await.map_err(store::pg)?;
            store::pending_values(&mut conn, x.workspace, &state.flow).await?
        } else {
            BTreeMap::new()
        };
        let mut writes: Vec<StepWrite> = Vec::new();
        let mut consumed: Vec<String> = Vec::new();
        let mut failure: Option<String> = None;
        for op in &todo {
            if let Some(e) = &ended {
                let why = failure_of(op, e);
                writes.push(StepWrite::new(op.seq, "failed").error(&why));
                failure = Some(why);
                break;
            }
            let made = made_of(&x.rows);
            let Some(action) = op.action.as_deref() else {
                // Part of another operation (a push trigger is the source's `auto: push`).
                writes.push(StepWrite::new(op.seq, "done"));
                continue;
            };
            if op.op == "ensure_connection"
                && op.reuse
                && let Some(host) = op.input["host"].as_str()
            {
                match self.public_connection(&x, host).await {
                    Ok(Some(id)) => {
                        x.rows.retain(|r| r.seq != op.seq);
                        x.rows.push(StepRow {
                            seq: op.seq,
                            op: op.op.clone(),
                            state: "reused".into(),
                            object_id: Some(id.clone()),
                            detail: json!({}),
                        });
                        writes.push(StepWrite::new(op.seq, "reused").object(id));
                        continue;
                    }
                    // Gone since the plan: made below.
                    Ok(None) => {}
                    Err(e) => {
                        let (write, why) = before_call(op, e)?;
                        writes.push(write);
                        failure = Some(why);
                        break;
                    }
                }
            }
            let (input, given) = match self.prepare(op, &made, state, &pending) {
                Ok(prepared) => prepared,
                Err(e) => {
                    let (write, why) = before_call(op, e)?;
                    writes.push(write);
                    failure = Some(why);
                    break;
                }
            };
            match self
                .ports
                .invoke(&x.principal, x.workspace, action, input, true)
                .await
            {
                Ok(out) => {
                    // The workspace's public connection made meanwhile (another flow planned
                    // together) is reused, never this flow's to take back.
                    let made_state = if out["reused"] == true {
                        "reused"
                    } else {
                        "done"
                    };
                    // A project answers by its slug where it has no id in its view.
                    let id = out["id"]
                        .as_str()
                        .or_else(|| out["slug"].as_str())
                        .map(str::to_owned);
                    let detail = match op.op.as_str() {
                        "create_project" => json!({ "slug": out["slug"] }),
                        "create_environment" | "create_database" | "create_resource" => {
                            json!({ "name": out["name"] })
                        }
                        // The flow knows the kind of the connection it made: `undo` needs no list
                        // of connections to keep a public one, so a list that cannot be read then
                        // changes nothing.
                        "ensure_connection" => out["kind"]
                            .as_str()
                            .map_or_else(|| json!({}), |kind| json!({ "kind": kind })),
                        _ => json!({}),
                    };
                    x.rows.retain(|r| r.seq != op.seq);
                    x.rows.push(StepRow {
                        seq: op.seq,
                        op: op.op.clone(),
                        state: made_state.into(),
                        object_id: id.clone(),
                        detail: detail.clone(),
                    });
                    let mut write = StepWrite::new(op.seq, made_state).detail(detail);
                    if let Some(id) = id {
                        write = write.object(id);
                    }
                    writes.push(write);
                    if given {
                        consumed.push(op.subject.clone());
                    }
                }
                Err(e) if transient(&e) => return Err(StepError::Transient(e.to_string())),
                Err(e) => {
                    let why = failure_of(op, &e);
                    writes.push(StepWrite::new(op.seq, "failed").error(&why));
                    failure = Some(why);
                    break;
                }
            }
        }
        let tx = cx.tx().await?;
        for write in &writes {
            store::write_step(tx, x.workspace, &state.flow, write).await?;
            store::publish(
                tx,
                x.workspace,
                store::STEP,
                store::step_event(&state.flow, label, write),
            )
            .await?;
        }
        if !consumed.is_empty() {
            store::delete_pending(tx, x.workspace, &state.flow, Some(&consumed)).await?;
        }
        Ok(match failure {
            Some(why) => Next::fail(why),
            None => Next::next(next),
        })
    }

    /// What an operation sends: its input with what earlier steps made, a create's request key,
    /// and a given value opened and sent as text (`literal`: a `${{` in it is never read as a
    /// reference) and as a secret (`kind: secret`: write-only, so no
    /// member reads it back, also with `secrets:read`); and whether it took a given value.
    fn prepare(
        &self,
        op: &PlanOp,
        made: &Made,
        state: &CreateState,
        pending: &BTreeMap<String, String>,
    ) -> Result<(Value, bool), StepError> {
        let given = if op.input["value"] == "${given}" {
            let sealed = pending.get(&op.subject).ok_or_else(|| {
                StepError::permanent(format!(
                    "no value was given for `{}`: retry the flow with one",
                    op.subject
                ))
            })?;
            let aad = format!("deploy-flow:{}:{}", state.flow, op.subject);
            Some(self.ports.open(sealed, &aad)?)
        } else {
            None
        };
        let mut input = resolve(&op.input, made, &state.flow, given.as_deref())?;
        if given.is_some() {
            input["literal"] = json!(true);
            input["kind"] = json!("secret");
        }
        if CREATES.contains(&op.op.as_str()) {
            input["request_key"] = json!(format!("{}:{}:{}", state.flow, state.run, op.seq));
        }
        Ok((input, given.is_some()))
    }
}

impl CreateProgram {
    /// Why the deploy may not run, if it may not: the key or session that pressed create has
    /// ended, or the run lacks `deployments:create` (the deploy has no
    /// action of its own to check it).
    async fn may_deploy(&self, x: &Ctx, op: &PlanOp) -> Result<Option<String>, StepError> {
        match self.ports.alive(x.flow.credential.as_ref()).await {
            Ok(()) => {}
            Err(e) if transient(&e) => return Err(StepError::Transient(e.to_string())),
            Err(e) => return Ok(Some(failure_of(op, &e))),
        }
        Ok(self
            .ports
            .authorize(&x.principal, x.workspace, "deployments:create")
            .await
            .err()
            .map(|e| failure_of(op, &e)))
    }

    /// "The head" is the commit the ref names now, read from the repository: the deploy records
    /// it, and needs no commit the source's watcher has not seen yet. Any other source as is.
    async fn resolve_head(&self, x: &Ctx, source: DeploySource) -> Result<DeploySource, OneError> {
        if source != DeploySource::Head {
            return Ok(source);
        }
        let plan_source = x
            .flow
            .plan
            .as_ref()
            .map(|p| p["source"].clone())
            .ok_or_else(|| OneError::invalid("the flow lost its planned source"))?;
        match self
            .ports
            .head(&x.principal, x.workspace, &plan_source)
            .await
        {
            Ok(Some(sha)) => Ok(DeploySource::Commit { sha }),
            // Never replace a failed inspection with a second, unchecked ref lookup.
            Err(e) => Err(e),
            Ok(None) => Err(OneError::invalid(
                "Cannot verify the commit to deploy. Check the source and run the plan again.",
            )),
        }
    }

    /// `deploy`: the first deployment through the pipeline, keyed so a step run again starts
    /// none; without a deploy operation the flow ends here (its plan said why).
    async fn deploy(&self, cx: &mut StepCx<'_>, state: &mut CreateState) -> StepResult {
        let x = Self::load(cx, state).await?;
        let Some(op) = x.ops.iter().find(|o| o.op == "deploy").cloned() else {
            return self.finish(cx, state, &x, None).await;
        };
        if x.rows.iter().any(|r| r.seq == op.seq && r.state == "done") && state.pipeline.is_some() {
            return Ok(Next::next("follow"));
        }
        let made = made_of(&x.rows);
        let refused = |why: String| StepWrite::new(op.seq, "failed").error(&why);
        let resource = made.resource.clone();
        let source: Option<DeploySource> = serde_json::from_value(op.input["source"].clone()).ok();
        let (Some(resource), Some(mut source)) = (resource, source) else {
            // Said on the step and diagnosed, as a refused deploy
            // is: what the flow made stays for a retry.
            let why = failure_of(
                &op,
                &OneError::invalid("the deploy has no resource or source"),
            );
            record_step(
                cx,
                x.workspace,
                &state.flow,
                "deploy",
                &refused(why.clone()),
            )
            .await?;
            state.failure = Some(why);
            return Ok(Next::next("diagnose"));
        };
        let mut fail = self.may_deploy(&x, &op).await?;
        // Read only for a deploy that may run: a refused one
        // reads nothing from the repository.
        if fail.is_none() {
            match self.resolve_head(&x, source.clone()).await {
                Ok(checked) => source = checked,
                Err(e) if transient(&e) => return Err(StepError::Transient(e.to_string())),
                Err(e) => fail = Some(failure_of(&op, &e)),
            }
        }
        let mut write = None;
        if fail.is_none() {
            let order = DeployOrder {
                workspace: x.workspace,
                resource,
                trigger: trigger_of(&x.principal),
                trigger_detail: json!({ "flow": state.flow, "run": state.run,
                                        "by": x.principal.flow_provenance() }),
                source,
                actor: x.principal.account(),
                options: DeployOptions::default(),
                key: Some(format!("{}:{}:deploy", state.flow, state.run)),
            };
            // From here on nothing the flow made is removed (plan §6). The step says so in its
            // own committed write before the pipeline is asked: an answer lost after the
            // deployment began (attempts run out, so this step's state is never kept) must not
            // let `undo` take back what the deployment uses.
            state.deploy_started = true;
            let mut began = cx.pool().begin().await.map_err(store::pg)?;
            let requested =
                StepWrite::new(op.seq, "running").detail(json!({ "requested": state.run }));
            store::mark_running(&mut began, x.workspace, &state.flow, &requested).await?;
            store::publish(
                &mut began,
                x.workspace,
                store::STEP,
                store::step_event(&state.flow, "deploy", &requested),
            )
            .await?;
            began.commit().await.map_err(store::pg)?;
            match self.ports.deploy(order).await {
                Ok(started) => {
                    state.deployment = Some(started.deployment.clone());
                    state.pipeline = Some(started.program.clone());
                    let until = cx.now() + FOLLOW_DEADLINE;
                    state.follow_until = Some(until.unix_timestamp());
                    write = Some(
                        StepWrite::new(op.seq, "done")
                            .object(started.deployment)
                            .detail(json!({ "program": started.program, "requested": state.run })),
                    );
                }
                Err(e) if transient(&e) => return Err(StepError::Transient(e.to_string())),
                Err(e) => fail = Some(failure_of(&op, &e)),
            }
        }
        // A deploy that answered nothing says so on its step too, and is diagnosed: it
        // was asked, so nothing is removed.
        let write = match (fail.clone(), write) {
            (None, Some(w)) => w,
            (why, _) => {
                let why = why.unwrap_or_else(|| {
                    failure_of(&op, &OneError::internal("the deploy answered nothing"))
                });
                fail = Some(why.clone());
                refused(why)
            }
        };
        record_step(cx, x.workspace, &state.flow, "deploy", &write).await?;
        Ok(match fail {
            Some(why) => {
                state.failure = Some(why);
                Next::next("diagnose")
            }
            None => Next::next("follow"),
        })
    }

    /// `follow`: waits for the deployment (every 5 s, 45 min at most).
    async fn follow(&self, cx: &mut StepCx<'_>, state: &mut CreateState) -> StepResult {
        let Some(program) = state.pipeline.clone() else {
            return Err(StepError::permanent("nothing to follow"));
        };
        let progress = {
            let mut conn = cx.pool().acquire().await.map_err(store::pg)?;
            self.ports.progress(&mut conn, &program).await?
        };
        match progress {
            DeployProgress::Done { release } => {
                let x = Self::load(cx, state).await?;
                self.finish(cx, state, &x, release).await
            }
            DeployProgress::Failed(why) => {
                state.failure = Some(why);
                Ok(Next::next("diagnose"))
            }
            DeployProgress::Running => {
                let until = state.follow_until.unwrap_or(i64::MAX);
                if cx.now().unix_timestamp() >= until {
                    state.failure = Some("the deployment did not go live within 45 minutes".into());
                    return Ok(Next::next("diagnose"));
                }
                Ok(Next::sleep(cx.now(), FOLLOW_POLL))
            }
        }
    }

    /// `diagnose`: what failed and what to do next, then the flow ends `failed` (nothing is
    /// removed after a deploy began).
    async fn diagnose(&self, cx: &mut StepCx<'_>, state: &CreateState) -> StepResult {
        let why = state
            .failure
            .clone()
            .unwrap_or_else(|| "the deployment failed".to_owned());
        let facts = FailureFacts {
            phase: "deploy".into(),
            message: why.clone(),
            ..FailureFacts::default()
        };
        let explained = self.ports.explain(&facts).await;
        let diagnosis = json!({
            "step": "deploy",
            "deployment": state.deployment,
            "cause": explained.as_ref().map_or(why.as_str(), |e| e.cause.as_str()),
            "fix": explained.as_ref().map(|e| e.fix.clone()),
            "next": explained.as_ref().map_or_else(|| json!("retry"), |e| json!(e.next)),
            "explainer": explained.as_ref().map(|e| e.explainer.clone()),
        });
        let workspace = cx
            .workspace()
            .ok_or_else(|| StepError::permanent("the create program has no workspace"))?;
        let tx = cx.tx().await?;
        store::set_diagnosis(tx, workspace, &state.flow, &diagnosis).await?;
        Ok(Next::fail(why))
    }

    /// The flow's result: what it made, the deployment and its commit, the address or why
    /// there is none; then `succeeded`.
    async fn finish(
        &self,
        cx: &mut StepCx<'_>,
        state: &CreateState,
        x: &Ctx,
        release: Option<String>,
    ) -> StepResult {
        let made = made_of(&x.rows);
        let mut commit = None;
        if let Some(release) = &release
            && let Ok(r) = self
                .ports
                .invoke(
                    &x.principal,
                    x.workspace,
                    "resources.releases.get",
                    json!({ "release": release }),
                    true,
                )
                .await
        {
            commit = r["source"]["commit"].as_str().map(str::to_owned);
        }
        let mut address = None;
        if let Some(resource) = &made.resource
            && let Ok(r) = self
                .ports
                .invoke(
                    &x.principal,
                    x.workspace,
                    "resources.get",
                    json!({ "resource": resource }),
                    true,
                )
                .await
            && let Some(host) = r["spec"]["routes"][0]["hosts"][0].as_str()
        {
            address = Some(format!("https://{host}"));
        }
        let skipped = x
            .flow
            .plan
            .as_ref()
            .and_then(|p| p["skipped"].as_array().cloned())
            .unwrap_or_default();
        let reason_of = |op: &str| {
            skipped
                .iter()
                .find(|s| s["op"] == op)
                .and_then(|s| s["reason"].as_str())
                .map(str::to_owned)
        };
        let address_reason = if address.is_some() {
            None
        } else if state.deployment.is_none() {
            reason_of("deploy").or_else(|| Some("not_deployed".into()))
        } else {
            reason_of("bind_domain").or_else(|| Some("no_route".into()))
        };
        let result = json!({
            "connection": made.connection,
            "project": made.project_slug.clone().or_else(|| x.flow.plan.as_ref()
                .and_then(|p| p["names"]["project"].as_str().map(str::to_owned))),
            "environment": made.environment.clone().or_else(|| x.flow.plan.as_ref()
                .and_then(|p| p["names"]["environment"].as_str().map(str::to_owned))),
            "resource": made.resource,
            "database": made.database,
            "deployment": state.deployment,
            "release": release,
            "commit": commit,
            "address": address,
            "address_reason": address_reason,
        });
        let tx = cx.tx().await?;
        store::finish(tx, x.workspace, &state.flow, "succeeded", Some(&result)).await?;
        store::publish(
            tx,
            x.workspace,
            store::SUCCEEDED,
            store::event(&state.flow, "succeeded"),
        )
        .await?;
        Next::done(&result)
    }

    /// `undo` (failed) and `cancel`: takes back what this flow made, before a deploy only. What it
    /// keeps, and why, is on the flow's result (`kept`), and also on the object's step
    /// (`kept: …`) except for the public connection, which always stays; nothing stays silently.
    #[allow(
        clippy::too_many_lines,
        reason = "each kind of object taken back its own way, in reverse order"
    )]
    async fn undo(&self, cx: &mut StepCx<'_>, state: &CreateState, ending: &str) -> StepResult {
        let x = Self::load(cx, state).await?;
        let mut writes = Vec::new();
        let mut removed = Vec::new();
        let mut kept: Vec<Value> = Vec::new();
        // On its last attempt a removal that keeps failing is kept and said (`kept: …`), so the
        // flow still ends instead of staying `applying` after the engine gives up on `undo`.
        let last = cx.attempt() >= SPEC.max_attempts;
        let mut undone = std::collections::BTreeSet::new();
        let before_deploy = !deploy_began(state, &x.rows);
        if before_deploy {
            let mut rows: Vec<&StepRow> = x.rows.iter().filter(|r| r.state == "done").collect();
            rows.sort_by_key(|r| std::cmp::Reverse(r.seq));
            // The kind of each connection, read once when the flow made one whose kind its step
            // does not hold (a step an older version made holds none).
            let kinds = if rows
                .iter()
                .any(|r| r.op == "ensure_connection" && kind_of(r).is_none())
            {
                Some(self.connection_kinds(&x).await)
            } else {
                None
            };
            for row in rows {
                let Some(id) = row.object_id.clone() else {
                    continue;
                };
                // What to call, or why the object stays.
                let removal: Result<(&str, Value), String> = match row.op.as_str() {
                    "create_resource" | "create_database" => {
                        match self.deployed_elsewhere(&x, &id).await {
                            Ok(false) => {
                                // A kind that holds data is destroyed with its name typed again:
                                // the name the flow made it with.
                                let mut input = json!({ "resource": id, "no_export": true });
                                if let Some(name) = row.detail["name"].as_str() {
                                    input["confirm"] = json!(name);
                                }
                                Ok(("resources.delete", input))
                            }
                            Ok(true) => {
                                Err("a deployment the flow did not start uses it".to_owned())
                            }
                            Err(e) if transient(&e) && !last => {
                                return Err(StepError::Transient(e.to_string()));
                            }
                            Err(e) => Err(format!("its deployments could not be read: {e}")),
                        }
                    }
                    "create_environment" => Ok((
                        "resources.environments.delete",
                        json!({ "environment": id }),
                    )),
                    "create_project" => {
                        let slug = row.detail["slug"].as_str().unwrap_or_default().to_owned();
                        match self
                            .ports
                            .invoke(
                                &x.principal,
                                x.workspace,
                                "resources.list",
                                json!({ "project": slug }),
                                false,
                            )
                            .await
                        {
                            Ok(l)
                                if l.as_array()
                                    .or_else(|| l["resources"].as_array())
                                    .is_some_and(|a| !a.is_empty()) =>
                            {
                                Err("the project still holds resources (kept above, or not the \
                                     flow's)"
                                    .to_owned())
                            }
                            Ok(_) => {
                                Ok(("projects.delete", json!({ "slug": slug, "confirm": slug })))
                            }
                            Err(e) if transient(&e) && !last => {
                                return Err(StepError::Transient(e.to_string()));
                            }
                            Err(e) => Err(format!("its resources could not be read: {e}")),
                        }
                    }
                    // The workspace's public connection (kind `none`) stays: other flows reuse it
                    // and it holds no credential. Said on the result
                    // only: it is no failure to retry. A connection of another kind holds a
                    // credential and is taken back; one no
                    // longer listed is gone, which its removal answers.
                    "ensure_connection" => match kind_of(row)
                        .map(|k| Ok(BTreeMap::from([(id.clone(), k.to_owned())])))
                        .as_ref()
                        .or(kinds.as_ref())
                    {
                        Some(Ok(kinds)) if kinds.get(&id).is_some_and(|k| k == "none") => {
                            kept.push(json!({ "op": row.op, "object": id,
                                "why": "the workspace's public connection stays: other flows reuse it" }));
                            continue;
                        }
                        Some(Ok(_)) => Ok(("sources.disconnect", json!({ "connection": id }))),
                        Some(Err(e)) if transient(e) && !last => {
                            return Err(StepError::Transient(e.to_string()));
                        }
                        Some(Err(e)) => Err(format!("its kind could not be read: {e}")),
                        None => continue,
                    },
                    _ => continue,
                };
                let (action, input) = match removal {
                    Ok(call) => call,
                    Err(why) => {
                        writes.push(
                            StepWrite::new(row.seq, "done")
                                .object(id.clone())
                                .error(&format!("kept: {why}")),
                        );
                        kept.push(json!({ "op": row.op, "object": id, "why": why }));
                        continue;
                    }
                };
                let mut outcome = self
                    .ports
                    .invoke(&x.principal, x.workspace, action, input.clone(), false)
                    .await;
                if matches!(&outcome, Err(OneError::Conflict(why)) if why.starts_with("prevent_destroy_set"))
                {
                    // The flow's own database, which never ran, is protected by default: clear
                    // the protection as the creator (the resources plugin still checks they may),
                    // then take it back.
                    let cleared = self
                        .ports
                        .invoke(
                            &x.principal,
                            x.workspace,
                            "resources.update",
                            json!({ "resource": id, "prevent_destroy": false }),
                            false,
                        )
                        .await;
                    if cleared.is_ok() {
                        outcome = self
                            .ports
                            .invoke(&x.principal, x.workspace, action, input, false)
                            .await;
                    }
                }
                let gone = match &outcome {
                    Ok(_) | Err(OneError::NotFound(_)) => true,
                    Err(OneError::Conflict(why)) if why.starts_with("deleted") => true,
                    Err(e) if transient(e) && !last => {
                        return Err(StepError::Transient(e.to_string()));
                    }
                    Err(_) => false,
                };
                if gone {
                    removed.push(json!({ "op": row.op, "object": id }));
                    undone.insert(row.seq);
                    writes.push(StepWrite::new(row.seq, "undone").object(id));
                } else if let Err(e) = outcome {
                    writes.push(
                        StepWrite::new(row.seq, "done")
                            .object(id.clone())
                            .error(&format!("kept: {e}")),
                    );
                    kept.push(json!({ "op": row.op, "object": id, "why": e.to_string() }));
                }
            }
            // What was applied to an object taken back (a variable, a trigger) is undone too:
            // a retry applies it again on the object it makes anew.
            let mut ops: Vec<&PlanOp> = x.ops.iter().collect();
            ops.sort_by_key(|o| o.seq);
            for op in ops {
                if CREATES.contains(&op.op.as_str())
                    || !op.after.iter().any(|seq| undone.contains(seq))
                    || !x.rows.iter().any(|r| r.seq == op.seq && r.state == "done")
                {
                    continue;
                }
                undone.insert(op.seq);
                writes.push(StepWrite::new(op.seq, "undone"));
            }
        }
        let tx = cx.tx().await?;
        for write in &writes {
            store::write_step(tx, x.workspace, &state.flow, write).await?;
            store::publish(
                tx,
                x.workspace,
                store::STEP,
                store::step_event(&state.flow, "undo", write),
            )
            .await?;
        }
        // What `undo` took back and kept; after a deploy began nothing is taken back and
        // the diagnosis says why the flow failed.
        let result = json!({ "removed": removed, "kept": kept });
        store::finish(
            tx,
            x.workspace,
            &state.flow,
            ending,
            before_deploy.then_some(&result),
        )
        .await?;
        store::publish(
            tx,
            x.workspace,
            store::FAILED,
            store::event(&state.flow, ending),
        )
        .await?;
        if !removed.is_empty() || !kept.is_empty() {
            cx.audit(
                "deploy-flow.undo",
                json!({ "flow": state.flow, "removed": removed, "kept": kept }),
            )
            .await?;
        }
        Next::done(
            &json!({ "flow": state.flow, "status": ending, "removed": removed, "kept": kept }),
        )
    }
}

#[async_trait]
impl Program for CreateProgram {
    const KIND: &'static str = KIND;
    type State = CreateState;

    fn spec(&self) -> Spec {
        SPEC
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut CreateState) -> StepResult {
        let label = cx.label().to_owned();
        if let Some((_, kinds, next)) = APPLY.iter().find(|(l, _, _)| *l == label) {
            return self.apply(cx, state, &label, kinds, next).await;
        }
        match label.as_str() {
            "deploy" => self.deploy(cx, state).await,
            "follow" => self.follow(cx, state).await,
            "diagnose" => self.diagnose(cx, state).await,
            "undo" => self.undo(cx, state, "failed").await,
            "cancel" => self.undo(cx, state, "canceled").await,
            other => Err(StepError::permanent(format!(
                "deploy-flow.create has no step `{other}`"
            ))),
        }
    }
}

/// The plugin's ports: the action layer as the stored principal, the installation's `Sealer`,
/// the pipeline, the program engine, the explainers and the liveness of the credential that
/// created the flow.
pub(crate) struct Live(pub(crate) Arc<std::sync::OnceLock<crate::Deps>>);

impl Live {
    fn deps(&self) -> Result<&crate::Deps, OneError> {
        self.0
            .get()
            .ok_or_else(|| OneError::NotConfigured("the deploy-flow plugin is not started".into()))
    }
}

#[async_trait]
impl Ports for Live {
    async fn invoke(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        name: &str,
        input: Value,
        checked: bool,
    ) -> Result<Value, OneError> {
        let deps = self.deps()?;
        let cx = ever_one_plugin_api::ActionContext {
            principal: principal.clone(),
            workspace,
        };
        if checked {
            return ever_one_plugin_api::invoke(&deps.actions, &deps.tenancy, &cx, name, input)
                .await;
        }
        let action = deps
            .actions
            .get(name)
            .ok_or_else(|| OneError::not_found(format!("action `{name}`")))?;
        action.run(&cx, input).await
    }

    async fn authorize(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> Result<(), OneError> {
        use ever_one_core::Authorizer as _;
        self.deps()?
            .tenancy
            .authorize(principal, workspace, permission)
            .await
    }

    fn open(&self, sealed: &str, aad: &str) -> Result<String, OneError> {
        let bytes = self
            .deps()?
            .sealer
            .open(sealed, aad)
            .map_err(|_| OneError::internal("a pending value does not open"))?;
        String::from_utf8(bytes).map_err(|_| OneError::internal("a pending value is not text"))
    }

    async fn deploy(&self, order: DeployOrder) -> Result<Requested, OneError> {
        self.deps()?.deploys.request(order).await
    }

    async fn progress(
        &self,
        conn: &mut PgConnection,
        program: &str,
    ) -> Result<DeployProgress, OneError> {
        let starter = self
            .deps()?
            .starter
            .as_ref()
            .ok_or_else(|| OneError::NotConfigured("this build runs no programs".into()))?;
        let id = ever_one_programs::ProgramId::parse(program)?;
        let Some(view) = starter.get(conn, &id).await? else {
            return Ok(DeployProgress::Failed(
                "the deployment's program is gone".into(),
            ));
        };
        let said = |fallback: &str| {
            view.last_error
                .clone()
                .unwrap_or_else(|| fallback.to_owned())
        };
        Ok(match view.status {
            ever_one_programs::Status::Succeeded => {
                let outcome = view.outcome.clone().unwrap_or_default();
                if outcome["failed"] == true || outcome["canceled"] == true {
                    DeployProgress::Failed(said("the deployment did not go live"))
                } else if outcome["skipped"] == true {
                    DeployProgress::Failed("the deployment was skipped: nothing to deploy".into())
                } else {
                    DeployProgress::Done {
                        release: outcome["release"].as_str().map(str::to_owned),
                    }
                }
            }
            ever_one_programs::Status::Failed | ever_one_programs::Status::Canceled => {
                DeployProgress::Failed(said("the deployment did not go live"))
            }
            _ => DeployProgress::Running,
        })
    }

    async fn explain(&self, facts: &FailureFacts) -> Option<Explanation> {
        self.deps().ok()?.explainers.explain(facts).await
    }

    async fn head(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        source: &Value,
    ) -> Result<Option<String>, OneError> {
        let deps = self.deps()?;
        let (Some(host), Some(repo)) = (source["host"].as_str(), source["repo"].as_str()) else {
            return Ok(None);
        };
        let cx = ever_one_vcs_api::ReadCx {
            workspace,
            principal: principal.clone(),
        };
        // The located form detection keeps (`host:owner/name`), as detect reads it.
        let locator = ever_one_vcs_api::RepoLocator {
            address: format!("{host}:{repo}"),
            host: None,
            connection: source["connection"].as_str().map(str::to_owned),
        };
        let Some(located) = deps.reader.locate(&cx, &locator).await? else {
            return Ok(None);
        };
        let Some(commit) = deps
            .reader
            .resolve_ref(&cx, &located, source["ref"].as_str().unwrap_or("main"))
            .await?
        else {
            return Ok(None);
        };
        let tree =
            ever_one_build_detect::RemoteTree::new(deps.reader.clone(), cx, located, &commit);
        crate::detect::check_build_source(&tree, source["root"].as_str()).await?;
        Ok(Some(commit))
    }

    async fn alive(&self, credential: Option<&Value>) -> Result<(), OneError> {
        let Some(credential) = credential else {
            return Ok(());
        };
        let tenancy = &self.deps()?.tenancy;
        let id = credential["id"].as_str().unwrap_or_default();
        match credential["kind"].as_str() {
            // Each refusal names why, so the flow's failure tells the owner what to undo (a paused
            // key stops its flow as its own requests stop).
            Some("api_key") => match tenancy.api_key_standing(id).await? {
                KeyStanding::Live => Ok(()),
                KeyStanding::Ended => Err(OneError::forbidden(
                    "the API key that created this flow was revoked or has expired: start the flow again",
                )),
                KeyStanding::Paused => Err(OneError::forbidden(
                    "the API key that created this flow is paused: resume it, or use another key or your session, and start the flow again",
                )),
                KeyStanding::Restricted => Err(OneError::forbidden(
                    "the API key that created this flow is restricted to some scopes now, and a deploy flow acts on the whole workspace: start the flow again with an unrestricted key or from your session",
                )),
            },
            Some("session") => {
                if !tenancy.session_live(id).await? {
                    return Err(OneError::forbidden(
                        "the session that created this flow has ended (signed out, revoked or expired): start the flow again",
                    ));
                }
                // The sign-in method it was created with (the team's requirement, met by signing
                // in with it or by a step-up proof that expires): the session's own requests are
                // refused once it no longer satisfies it, so are the flow's.
                let Some(method) = credential["method"].as_str() else {
                    return Ok(());
                };
                let session = <ever_one_core::SessionId as std::str::FromStr>::from_str(id)
                    .map_err(|_| {
                        OneError::forbidden(
                            "the session that created this flow is not one the platform knows",
                        )
                    })?;
                if tenancy.session_satisfies(session, method).await? {
                    Ok(())
                } else {
                    Err(OneError::forbidden(format!(
                        "the session that created this flow no longer satisfies the sign-in `{method}` it was created with (its proof expired): sign in again and start the flow again"
                    )))
                }
            }
            _ => Err(OneError::forbidden(
                "the credential that created this flow is not one the platform knows",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::OneError;

    use super::transient;

    #[test]
    fn a_conflict_that_names_its_reason_is_not_waited_out() {
        assert!(!transient(&OneError::conflict(
            "not-placed: `web` has no placement"
        )));
        assert!(!transient(&OneError::conflict(
            "name-taken: `x` already has a resource"
        )));
        assert!(!transient(&OneError::invalid("invalid-input: no")));
        // The controls: a lock, an upstream failure and a limit pass by waiting.
        assert!(transient(&OneError::conflict("row locked")));
        assert!(transient(&OneError::TooMany("slow down".into())));
        assert!(transient(&OneError::Upstream {
            service: "git".into(),
            message: "503".into(),
        }));
    }
}
