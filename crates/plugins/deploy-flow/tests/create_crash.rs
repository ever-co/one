//! Spec 083 (A-H62-4): the create program `deploy-flow.create` on the engine's harness (real
//! Postgres, a fake clock, crash injection). A crash at every label (`BeforeStep`, `BeforeCommit`,
//! `AfterCommit`), and inside `undo` and `diagnose`, resumes to the same end: exactly the plan's
//! objects (compared by request key), one deployment, the given value set on the app (variables
//! are upserts by name, so how often it was sent is not the claim) and its sealed row gone. The
//! world around the program (the actions, the pipeline) is in memory and answers request keys the
//! way the real plugins do; the control world that ignores them shows the test sees a duplicate.
//! Also: a retry after compensation, attempts exhausted
//! (at the deploy and inside `undo`), a value that is missing, and a second principal.
//!
//! Without `DATABASE_URL` the tests skip.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    missing_docs,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, Principal, SessionId, WorkspaceId};
use ever_one_deploy_api::pipeline::{DeployOrder, Requested};
use ever_one_plugin_api::Plugin as _;
use ever_one_plugin_deploy_flow::DeployFlowPlugin;
use ever_one_plugin_deploy_flow::program::{CreateProgram, CreateState, DeployProgress, Ports};
use ever_one_preflight_api::{Explanation, FailureFacts};
use ever_one_programs::harness::ProgramHarness;
use ever_one_programs::{Point, StartOptions, Status};
use serde_json::{Value, json};
use sqlx::PgConnection;

/// The value given for `SECRET`.
const GIVEN: &str = "given-value-1f2e";

/// What the in-memory platform holds.
#[derive(Default)]
struct Inner {
    /// Live objects: id → (the action that made it, its request key, its name).
    objects: BTreeMap<String, (String, String, String)>,
    /// Request key → object.
    keys: BTreeMap<String, String>,
    /// Variables by (resource, name) → value, and how many times each was set.
    variables: BTreeMap<(String, String), (String, u32)>,
    /// Deploy key → deployment.
    deploys: BTreeMap<String, String>,
    next: u64,
    /// Flows whose request keys are ignored (the control).
    ignore_keys: BTreeSet<String>,
    /// Flows whose deployment fails.
    failing: BTreeSet<String>,
    /// Flows whose pipeline starts the deployment, then answers an upstream error every time
    /// (an answer lost after the deployment began).
    deploy_errors: BTreeSet<String>,
    /// Flows whose removals answer an upstream error every time (an undo that cannot finish).
    removal_errors: BTreeSet<String>,
    /// Flows whose `BOOM` variable is accepted now (a retry after the cause was fixed).
    boom_fixed: BTreeSet<String>,
    /// Accounts refused `deployments:create` (a second principal).
    no_deploy: BTreeSet<AccountId>,
    /// Variables set as literal text (`literal: true`), by (resource, name).
    literal: BTreeSet<(String, String)>,
    /// Variables set as secrets (`kind: secret`), by (resource, name).
    secret_kind: BTreeSet<(String, String)>,
    /// Credentials (key or session ids) that ended.
    dead: BTreeSet<String>,
    /// Flow → the credential that ends once the flow's project is made (mid-run).
    end_after_project: BTreeMap<String, String>,
    /// Whose principal read the head, in order.
    heads: Vec<Option<AccountId>>,
    /// Flows whose app has a deployment the flow did not start.
    busy: BTreeSet<String>,
    /// Every project holds a resource no flow made.
    holds_others: bool,
    /// Flows whose connection holds a credential (kind `token`, not the public `none`).
    credential_connections: BTreeSet<String>,
    /// The connect action answers the kind of the connection, as the sources plugin's does. Off, it
    /// answers none: a step made before the step held the kind, which the other tests keep.
    connect_answers_kind: bool,
    /// The connections list cannot be read (it times out) while `undo` runs (its reads are the
    /// unchecked ones).
    list_fails_in_undo: bool,
    /// How many times `undo` read the connections list.
    list_reads_in_undo: u32,
}

/// The flow an object (or a request key) belongs to.
fn flow_of_key(key: &str) -> String {
    key.split(':').next().unwrap_or_default().to_owned()
}

#[derive(Default)]
struct World(Mutex<Inner>);

impl World {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Live objects of `flow`, counted by the action that made them.
    fn objects_of(&self, flow: &str) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for (action, key, _) in self.lock().objects.values() {
            if key.starts_with(&format!("{flow}:")) {
                *out.entry(action.clone()).or_default() += 1;
            }
        }
        out
    }

    fn deployments_of(&self, flow: &str) -> usize {
        self.lock()
            .deploys
            .keys()
            .filter(|k| k.starts_with(&format!("{flow}:")))
            .count()
    }

    fn secret_of(&self, flow: &str) -> Option<(String, u32)> {
        self.variable_of(flow, "SECRET")
    }

    /// The live app resource of `flow` (`shop`).
    fn app_of(&self, flow: &str) -> Option<String> {
        self.lock()
            .objects
            .iter()
            .find(|(_, (action, key, name))| {
                action == "resources.create"
                    && key.starts_with(&format!("{flow}:"))
                    && name == "shop"
            })
            .map(|(id, _)| id.clone())
    }

    /// A variable of `flow`'s live app: its value and how many times it was set.
    fn variable_of(&self, flow: &str, name: &str) -> Option<(String, u32)> {
        let resource = self.app_of(flow)?;
        self.lock()
            .variables
            .get(&(resource, name.to_owned()))
            .cloned()
    }

    /// The flow of a live object.
    fn flow_of_object(w: &Inner, id: &str) -> Option<String> {
        w.objects.get(id).map(|(_, key, _)| flow_of_key(key))
    }

    /// The workspace's live connections (public, kind `none`, unless the flow's holds a
    /// credential).
    fn connections(w: &Inner) -> Value {
        Value::Array(
            w.objects
                .iter()
                .filter(|(_, (action, _, _))| action == "sources.connect")
                .map(|(id, (_, key, host))| {
                    let kind = if w.credential_connections.contains(&flow_of_key(key)) {
                        "token"
                    } else {
                        "none"
                    };
                    json!({ "id": id, "host": host, "kind": kind, "status": "ok" })
                })
                .collect(),
        )
    }
}

const PREFIXES: &[(&str, &str)] = &[
    ("sources.connect", "con"),
    ("projects.create", "prj"),
    ("resources.environments.create", "env"),
    ("resources.create", "res"),
];

#[async_trait]
impl Ports for World {
    async fn invoke(
        &self,
        _principal: &Principal,
        _workspace: WorkspaceId,
        name: &str,
        input: Value,
        checked: bool,
    ) -> Result<Value, OneError> {
        let mut w = self.lock();
        if let Some((_, prefix)) = PREFIXES.iter().find(|(a, _)| *a == name) {
            let key = input["request_key"].as_str().unwrap_or_default().to_owned();
            let flow = key.split(':').next().unwrap_or_default().to_owned();
            let label = input["name"]
                .as_str()
                .or_else(|| input["host"].as_str())
                .unwrap_or_default()
                .to_owned();
            let answer = |w: &Inner, id: &str| {
                let mut out = json!({ "id": id, "slug": label, "name": label });
                if name == "sources.connect" && w.connect_answers_kind {
                    out["kind"] = json!(if w.credential_connections.contains(&flow) {
                        "token"
                    } else {
                        "none"
                    });
                }
                out
            };
            if !w.ignore_keys.contains(&flow)
                && let Some(id) = w.keys.get(&key).cloned()
                && w.objects.contains_key(&id)
            {
                return Ok(answer(&w, &id));
            }
            w.next += 1;
            let id = format!("{prefix}_{}", w.next);
            w.objects
                .insert(id.clone(), (name.to_owned(), key.clone(), label.clone()));
            w.keys.insert(key, id.clone());
            if name == "projects.create"
                && let Some(credential) = w.end_after_project.get(&flow).cloned()
            {
                w.dead.insert(credential);
            }
            return Ok(answer(&w, &id));
        }
        match name {
            "sources.connections" if !checked => {
                w.list_reads_in_undo += 1;
                if w.list_fails_in_undo {
                    return Err(OneError::Upstream {
                        service: "sources".into(),
                        message: "the list timed out".into(),
                    });
                }
                Ok(Self::connections(&w))
            }
            "sources.connections" => Ok(Self::connections(&w)),
            "resources.list" => Ok(if w.holds_others {
                json!([{ "id": "res_others" }])
            } else {
                json!([])
            }),
            // A deployment someone else started on a busy flow's app.
            "programs.list" => {
                let subject = input["subject"].as_str().unwrap_or_default();
                let busy = w.objects.get(subject).is_some_and(|(action, key, name)| {
                    action == "resources.create"
                        && name == "shop"
                        && w.busy.contains(&flow_of_key(key))
                });
                Ok(if busy {
                    json!([{ "id": "prg_other", "kind": "deployments.pipeline",
                             "subject": subject, "status": "running" }])
                } else {
                    json!([])
                })
            }
            "variables.set" => {
                let var = input["name"].as_str().unwrap_or_default().to_owned();
                let resource = input["resource"].as_str().unwrap_or_default().to_owned();
                let flow = World::flow_of_object(&w, &resource).unwrap_or_default();
                if var == "BOOM" && !w.boom_fixed.contains(&flow) {
                    return Err(OneError::invalid("invalid-input: `BOOM` is refused"));
                }
                let value = input["value"].as_str().unwrap_or_default().to_owned();
                if input["literal"] == true {
                    w.literal.insert((resource.clone(), var.clone()));
                }
                if input["kind"] == "secret" {
                    w.secret_kind.insert((resource.clone(), var.clone()));
                }
                let slot = w.variables.entry((resource, var.clone())).or_default();
                *slot = (value, slot.1 + 1);
                Ok(json!({ "id": format!("var_{var}") }))
            }
            "resources.delete" | "resources.environments.delete" | "sources.disconnect" => {
                let id = ["resource", "environment", "connection"]
                    .iter()
                    .find_map(|k| input[*k].as_str())
                    .unwrap_or_default()
                    .to_owned();
                if World::flow_of_object(&w, &id).is_some_and(|f| w.removal_errors.contains(&f)) {
                    return Err(OneError::Upstream {
                        service: "resources".into(),
                        message: "the removal timed out".into(),
                    });
                }
                w.objects
                    .remove(&id)
                    .map(|_| json!({ "deleted": id }))
                    .ok_or_else(|| OneError::not_found("object"))
            }
            "projects.delete" => {
                let slug = input["slug"].as_str().unwrap_or_default();
                // Every flow names its project `shop`: the newest live one is the flow's that
                // runs now (flows of one test run one after another).
                let found = w
                    .objects
                    .iter()
                    .filter(|(_, (action, _, name))| action == "projects.create" && name == slug)
                    .max_by_key(|(id, _)| id.trim_start_matches("prj_").parse::<u64>().unwrap_or(0))
                    .map(|(id, _)| id.clone());
                match found {
                    Some(id)
                        if World::flow_of_object(&w, &id)
                            .is_some_and(|f| w.removal_errors.contains(&f)) =>
                    {
                        Err(OneError::Upstream {
                            service: "projects".into(),
                            message: "the removal timed out".into(),
                        })
                    }
                    Some(id) => {
                        w.objects.remove(&id);
                        Ok(json!({ "deleted": slug }))
                    }
                    None => Err(OneError::not_found("project")),
                }
            }
            "resources.get" => {
                Ok(json!({ "spec": { "routes": [{ "hosts": ["shop.example.test"] }] } }))
            }
            "resources.releases.get" => Ok(json!({ "source": { "commit": "c0ffee" } })),
            other => Err(OneError::not_found(format!("action `{other}`"))),
        }
    }

    async fn authorize(
        &self,
        principal: &Principal,
        _workspace: WorkspaceId,
        permission: &str,
    ) -> Result<(), OneError> {
        if permission == "deployments:create"
            && principal
                .account()
                .is_some_and(|a| self.lock().no_deploy.contains(&a))
        {
            return Err(OneError::forbidden(
                "your role does not include `deployments:create`",
            ));
        }
        Ok(())
    }

    fn open(&self, sealed: &str, aad: &str) -> Result<String, OneError> {
        sealed
            .strip_prefix(&format!("{aad}|"))
            .map(str::to_owned)
            .ok_or_else(|| OneError::internal("sealed under other associated data"))
    }

    async fn deploy(&self, order: DeployOrder) -> Result<Requested, OneError> {
        let key = order.key.unwrap_or_default();
        let flow = key.split(':').next().unwrap_or_default().to_owned();
        let mut w = self.lock();
        let replayed = w.deploys.contains_key(&key);
        w.next += 1;
        let fresh = format!("dpl_{}", w.next);
        let deployment = w.deploys.entry(key).or_insert(fresh).clone();
        if w.deploy_errors.contains(&flow) {
            return Err(OneError::Upstream {
                service: "pipeline".into(),
                message: "no answer".into(),
            });
        }
        let program = if w.failing.contains(&flow) {
            format!("fail:{deployment}")
        } else {
            format!("ok:{deployment}")
        };
        Ok(Requested {
            deployment,
            program,
            queued: false,
            replayed,
        })
    }

    async fn progress(
        &self,
        _conn: &mut PgConnection,
        program: &str,
    ) -> Result<DeployProgress, OneError> {
        Ok(if program.starts_with("fail:") {
            DeployProgress::Failed("the release did not become ready".into())
        } else {
            DeployProgress::Done {
                release: Some("rel_1".into()),
            }
        })
    }

    async fn explain(&self, _facts: &FailureFacts) -> Option<Explanation> {
        None
    }

    async fn head(
        &self,
        principal: &Principal,
        _workspace: WorkspaceId,
        _source: &Value,
    ) -> Result<Option<String>, OneError> {
        self.lock().heads.push(principal.account());
        Ok(Some("c0ffee".into()))
    }

    async fn alive(&self, credential: Option<&Value>) -> Result<(), OneError> {
        let id = credential
            .and_then(|c| c["id"].as_str())
            .unwrap_or_default();
        if self.lock().dead.contains(id) {
            return Err(OneError::forbidden(
                "the API key that created this flow was revoked or has expired: start the flow again",
            ));
        }
        Ok(())
    }
}

/// The plan's operations, as `deploy-flow.plan` writes them, with what each builds on (`BOOM`: a
/// variable the world refuses, so the flow fails before its deploy).
fn operations(boom: bool) -> Value {
    let second = if boom { "BOOM" } else { "DATABASE_URL" };
    json!([
        { "seq": 1, "op": "ensure_connection", "subject": "fake", "action": "sources.connect",
          "input": { "host": "fake", "kind": "none" }, "reuse": false },
        { "seq": 2, "op": "create_project", "subject": "shop", "action": "projects.create",
          "input": { "name": "shop", "kind": "app" } },
        { "seq": 3, "op": "create_environment", "subject": "staging",
          "action": "resources.environments.create",
          "input": { "project": "${project}", "name": "staging" }, "after": [2] },
        { "seq": 4, "op": "create_database", "subject": "shop-db", "action": "resources.create",
          "input": { "project": "${project}", "environment": "staging", "kind": "database",
                     "name": "shop-db", "spec": { "engine": "postgres" } }, "after": [2, 3] },
        { "seq": 5, "op": "create_resource", "subject": "shop", "action": "resources.create",
          "input": { "project": "${project}", "environment": "staging", "kind": "app", "name": "shop",
                     "spec": { "source": { "kind": "git", "connection": "${connection}" } },
                     "labels": { "deploy-flow": "${flow}" } }, "after": [2, 3, 1, 4] },
        { "seq": 6, "op": "set_variable", "subject": "SECRET", "action": "variables.set",
          "input": { "resource": "${resource}", "name": "SECRET", "value": "${given}" },
          "after": [5, 4] },
        { "seq": 7, "op": "set_variable", "subject": second, "action": "variables.set",
          "input": { "resource": "${resource}", "name": second, "value": "${{ shop-db.url }}" },
          "after": [5, 4] },
        { "seq": 8, "op": "register_trigger", "subject": "acme/shop", "action": null,
          "input": { "auto": "push" }, "after": [5] },
        { "seq": 9, "op": "deploy", "subject": "shop", "action": null,
          "permission": "deployments:create", "input": { "source": { "kind": "head" } },
          "after": [5, 6, 7] }
    ])
}

async fn seed(pool: &ever_one_db::PgPool, ws: WorkspaceId, flow: &str, boom: bool) {
    let principal = Principal::Account {
        account: AccountId::new(),
        session: SessionId::new(),
    };
    seed_as(pool, ws, flow, boom, &principal, Some(GIVEN)).await;
}

/// A flow `applying` its plan as `principal`, with `given` sealed for `SECRET` (none: the value
/// is missing).
async fn seed_as(
    pool: &ever_one_db::PgPool,
    ws: WorkspaceId,
    flow: &str,
    boom: bool,
    principal: &Principal,
    given: Option<&str>,
) {
    seed_ops(pool, ws, flow, &operations(boom), principal, given).await;
}

/// A flow `applying` the operations `ops` as `principal`, with `given` sealed for `SECRET`.
async fn seed_ops(
    pool: &ever_one_db::PgPool,
    ws: WorkspaceId,
    flow: &str,
    ops: &Value,
    principal: &Principal,
    given: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO p_deploy_flow.flows
            (id, workspace_id, created_by, principal, surface, status, input, plan, plan_hash, run)
         VALUES ($1, $2, 'acc', $3, 'api', 'applying', '{}'::jsonb, $4, 'h', 1)",
    )
    .bind(flow)
    .bind(ws.to_string())
    .bind(serde_json::to_value(principal).unwrap())
    .bind(json!({ "operations": ops, "skipped": [],
                  "names": { "project": "shop", "environment": "staging" } }))
    .execute(pool)
    .await
    .unwrap();
    for op in ops.as_array().unwrap() {
        sqlx::query(
            "INSERT INTO p_deploy_flow.steps (flow_id, seq, op, subject, state)
             VALUES ($1, $2, $3, $4, 'pending')",
        )
        .bind(flow)
        .bind(i32::try_from(op["seq"].as_i64().unwrap()).unwrap())
        .bind(op["op"].as_str().unwrap())
        .bind(op["subject"].as_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
    }
    if let Some(given) = given {
        give(pool, flow, given).await;
    }
}

/// Records the credential that created `flow` (an API key's id), as create does.
async fn set_credential(pool: &ever_one_db::PgPool, flow: &str, key: &str) {
    sqlx::query("UPDATE p_deploy_flow.flows SET credential = $2 WHERE id = $1")
        .bind(flow)
        .bind(json!({ "kind": "api_key", "id": key }))
        .execute(pool)
        .await
        .unwrap();
}

/// The flow's result.
async fn result_of(pool: &ever_one_db::PgPool, flow: &str) -> Option<Value> {
    sqlx::query_scalar("SELECT result FROM p_deploy_flow.flows WHERE id = $1")
        .bind(flow)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A step's object.
async fn object_of(pool: &ever_one_db::PgPool, flow: &str, seq: i32) -> Option<String> {
    sqlx::query_scalar("SELECT object_id FROM p_deploy_flow.steps WHERE flow_id = $1 AND seq = $2")
        .bind(flow)
        .bind(seq)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Seals `value` for `SECRET` (as create and retry do).
async fn give(pool: &ever_one_db::PgPool, flow: &str, value: &str) {
    sqlx::query(
        "INSERT INTO p_deploy_flow.pending_values (flow_id, name, sealed) VALUES ($1, 'SECRET', $2)",
    )
    .bind(flow)
    .bind(format!("deploy-flow:{flow}:SECRET|{value}"))
    .execute(pool)
    .await
    .unwrap();
}

/// A step's state and error.
async fn step(pool: &ever_one_db::PgPool, flow: &str, seq: i32) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, error FROM p_deploy_flow.steps WHERE flow_id = $1 AND seq = $2")
        .bind(flow)
        .bind(seq)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn flow_status(pool: &ever_one_db::PgPool, flow: &str) -> (String, i64, Option<Value>) {
    let status: String = sqlx::query_scalar("SELECT status FROM p_deploy_flow.flows WHERE id = $1")
        .bind(flow)
        .fetch_one(pool)
        .await
        .unwrap();
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_deploy_flow.pending_values WHERE flow_id = $1")
            .bind(flow)
            .fetch_one(pool)
            .await
            .unwrap();
    let diagnosis: Option<Value> =
        sqlx::query_scalar("SELECT diagnosis FROM p_deploy_flow.flows WHERE id = $1")
            .bind(flow)
            .fetch_one(pool)
            .await
            .unwrap();
    (status, pending, diagnosis)
}

/// The harness, its world and a workspace, with the plugin's tables.
async fn harness() -> Option<(ProgramHarness, Arc<World>, WorkspaceId)> {
    let h = ProgramHarness::new().await.unwrap()?;
    let set = DeployFlowPlugin::new().migrations().unwrap();
    ever_one_db::apply(h.pool(), &set).await.unwrap();
    let world = Arc::new(World::default());
    h.register(CreateProgram::new(world.clone())).unwrap();
    Some((h, world, WorkspaceId::new()))
}

/// Runs `flow`'s program with a crash at `crash` (if any), then a new process to the end.
async fn run(
    h: &ProgramHarness,
    ws: WorkspaceId,
    flow: &str,
    crash: Option<(&str, Point)>,
) -> Status {
    let id = h
        .start_with::<CreateProgram>(
            Some(flow),
            &CreateState {
                flow: flow.to_owned(),
                run: 1,
                ..CreateState::default()
            },
            StartOptions {
                workspace: Some(ws),
                created_by: None,
                on_conflict: None,
            },
        )
        .await
        .unwrap()
        .id;
    let hits = h.crashes().hits().len();
    if let Some((label, point)) = crash {
        h.crash_at(label, point);
    }
    h.run_until_idle().await.unwrap();
    if let Some((label, point)) = crash {
        assert_eq!(
            h.crashes().hits().len(),
            hits + 1,
            "the crash at {label} {point:?} never happened"
        );
    }
    let next = h.restart();
    next.run_until_idle().await.unwrap();
    next.get(&id).await.unwrap().status
}

/// Starts run `run` of `flow`'s program and drives it to its end, moving the fake clock past
/// every retry's back-off (8 attempts take under 30 minutes; the hard deadline is 2 hours).
async fn run_to_end(h: &ProgramHarness, ws: WorkspaceId, flow: &str, run: u32) -> Status {
    let id = h
        .start_with::<CreateProgram>(
            Some(flow),
            &CreateState {
                flow: flow.to_owned(),
                run,
                ..CreateState::default()
            },
            StartOptions {
                workspace: Some(ws),
                created_by: None,
                on_conflict: None,
            },
        )
        .await
        .unwrap()
        .id;
    for _ in 0..60 {
        h.run_until_idle().await.unwrap();
        let status = h.get(&id).await.unwrap().status;
        if matches!(
            status,
            Status::Succeeded | Status::Failed | Status::Canceled
        ) {
            return status;
        }
        h.advance(std::time::Duration::from_mins(6));
    }
    panic!("run {run} of {flow} never ended");
}

/// What a retry (`deploy-flow.create { flow }`) writes before it starts run `run`: the flow
/// `applying` again and every step that did not make or reuse its object `pending` (the SQL
/// of `store::reset_steps` and `store::start`).
async fn retry_as_create_does(pool: &ever_one_db::PgPool, flow: &str, run: i32) {
    sqlx::query(
        "UPDATE p_deploy_flow.steps SET state = 'pending', error = NULL, finished_at = NULL
          WHERE flow_id = $1 AND state NOT IN ('done', 'reused', 'skipped')",
    )
    .bind(flow)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE p_deploy_flow.flows SET status = 'applying', run = $2, finished_at = NULL
          WHERE id = $1",
    )
    .bind(flow)
    .bind(run)
    .execute(pool)
    .await
    .unwrap();
}

fn flow_id(tag: &str) -> String {
    format!("dfl_{tag}{}", ulid::Ulid::new())
}

const LABELS: [&str; 10] = [
    "connection",
    "project",
    "environment",
    "database",
    "resources",
    "variables",
    "domain",
    "trigger",
    "deploy",
    "follow",
];
const POINTS: [Point; 3] = [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit];

fn the_plans_objects() -> BTreeMap<String, usize> {
    BTreeMap::from([
        ("projects.create".to_owned(), 1),
        ("resources.create".to_owned(), 2),
        ("resources.environments.create".to_owned(), 1),
        ("sources.connect".to_owned(), 1),
    ])
}

/// What `undo` keeps of the plan's objects: the workspace's public connection.
fn kept_by_undo() -> BTreeMap<String, usize> {
    BTreeMap::from([("sources.connect".to_owned(), 1)])
}

/// A-H62-4: a crash at every label, before the step, before its commit and after it, resumes to
/// exactly the plan's objects, one deployment and the given value on the app (a variable is an
/// upsert by name: a step run again sets it again, which is why the count is not asserted).
#[tokio::test]
async fn a_crash_at_every_step_resumes_to_the_same_end() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    // Without a crash (the reference end).
    let flow = flow_id("x");
    seed(h.pool(), ws, &flow, false).await;
    assert_eq!(run(&h, ws, &flow, None).await, Status::Succeeded);
    assert_eq!(world.objects_of(&flow), the_plans_objects());
    for label in LABELS {
        for point in POINTS {
            let flow = flow_id("c");
            seed(h.pool(), ws, &flow, false).await;
            let status = run(&h, ws, &flow, Some((label, point))).await;
            let case = format!("{label} {point:?}");
            assert_eq!(status, Status::Succeeded, "{case}");
            assert_eq!(world.objects_of(&flow), the_plans_objects(), "{case}");
            assert_eq!(world.deployments_of(&flow), 1, "{case}");
            let (value, _) = world.secret_of(&flow).expect("SECRET set");
            assert_eq!(value, GIVEN, "{case}");
            let (status, pending, _) = flow_status(h.pool(), &flow).await;
            assert_eq!(status, "succeeded", "{case}");
            assert_eq!(pending, 0, "{case}: the sealed value is gone");
        }
    }
    // The control: a world that ignores request keys makes a second project when the step
    // runs again after its call (the test sees a duplicate).
    let flow = flow_id("k");
    world.lock().ignore_keys.insert(flow.clone());
    seed(h.pool(), ws, &flow, false).await;
    run(&h, ws, &flow, Some(("project", Point::BeforeCommit))).await;
    assert_eq!(world.objects_of(&flow)["projects.create"], 2);
}

/// A-H62-4 inside compensation: a failure before the deploy takes back everything the
/// flow made, crash or not; after a failed deploy (`diagnose`) the objects stay.
#[tokio::test]
async fn compensation_and_diagnosis_resume_to_the_same_end() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let mut cases: Vec<Option<Point>> = vec![None];
    cases.extend(POINTS.map(Some));
    for point in &cases {
        let case = format!("undo {point:?}");
        let flow = flow_id("u");
        seed(h.pool(), ws, &flow, true).await;
        let status = run(&h, ws, &flow, point.map(|p| ("undo", p))).await;
        assert_eq!(status, Status::Failed, "{case}");
        assert_eq!(world.objects_of(&flow), kept_by_undo(), "{case}");
        assert_eq!(world.deployments_of(&flow), 0, "{case}");
        let (status, pending, _) = flow_status(h.pool(), &flow).await;
        assert_eq!((status.as_str(), pending), ("failed", 0), "{case}");
    }
    for point in &cases {
        let case = format!("diagnose {point:?}");
        let flow = flow_id("d");
        world.lock().failing.insert(flow.clone());
        seed(h.pool(), ws, &flow, false).await;
        let status = run(&h, ws, &flow, point.map(|p| ("diagnose", p))).await;
        assert_eq!(status, Status::Failed, "{case}");
        assert_eq!(world.objects_of(&flow), the_plans_objects(), "{case}: kept");
        assert_eq!(world.deployments_of(&flow), 1, "{case}");
        let (status, _, diagnosis) = flow_status(h.pool(), &flow).await;
        assert_eq!(status, "failed", "{case}");
        assert_eq!(diagnosis.unwrap()["step"], "deploy", "{case}");
    }
}

/// The pipeline starts the deployment but its answer is lost every time (the
/// step's attempts run out, so the engine keeps none of the step's state). What the flow made
/// stays, in run 1 and in run 2 of a retry (which starts from a fresh state): a deployment may
/// use it. The control: a failure before the deploy still takes everything back.
#[tokio::test]
async fn a_deploy_whose_answer_is_lost_keeps_what_the_flow_made() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("s");
    world.lock().deploy_errors.insert(flow.clone());
    seed(h.pool(), ws, &flow, false).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    assert_eq!(world.deployments_of(&flow), 1, "the pipeline started one");
    assert_eq!(
        world.objects_of(&flow),
        the_plans_objects(),
        "run 1 removed what a deployment uses"
    );
    assert_eq!(flow_status(h.pool(), &flow).await.0, "failed");
    retry_as_create_does(h.pool(), &flow, 2).await;
    assert_eq!(run_to_end(&h, ws, &flow, 2).await, Status::Failed);
    assert_eq!(
        world.objects_of(&flow),
        the_plans_objects(),
        "run 2 removed what a deployment uses"
    );
    assert_eq!(flow_status(h.pool(), &flow).await.0, "failed");
    let control = flow_id("sc");
    seed(h.pool(), ws, &control, true).await;
    assert_eq!(run_to_end(&h, ws, &control, 1).await, Status::Failed);
    assert_eq!(
        world.objects_of(&control),
        kept_by_undo(),
        "the control: taken back"
    );
}

/// A step after `variables` fails before the deploy, `undo` takes the app
/// back, and the retry makes a new one: every variable is set on the new app again (the given
/// value too), not skipped because it was set on the app that is gone.
#[tokio::test]
async fn a_retry_after_compensation_sets_every_variable_on_the_new_app() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("r");
    seed(h.pool(), ws, &flow, true).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    assert_eq!(world.objects_of(&flow), kept_by_undo(), "undo took it back");
    assert_eq!(
        step(h.pool(), &flow, 6).await.0,
        "undone",
        "SECRET was set on the app undo removed"
    );
    world.lock().boom_fixed.insert(flow.clone());
    retry_as_create_does(h.pool(), &flow, 2).await;
    give(h.pool(), &flow, GIVEN).await;
    assert_eq!(run_to_end(&h, ws, &flow, 2).await, Status::Succeeded);
    assert_eq!(world.objects_of(&flow), the_plans_objects());
    assert_eq!(
        world
            .variable_of(&flow, "SECRET")
            .map(|(v, _)| v)
            .as_deref(),
        Some(GIVEN),
        "the new app has the given value"
    );
    assert!(
        world.variable_of(&flow, "BOOM").is_some(),
        "the control: the step that failed runs again"
    );
    assert_eq!(world.deployments_of(&flow), 1);
    let (status, pending, _) = flow_status(h.pool(), &flow).await;
    assert_eq!((status.as_str(), pending), ("succeeded", 0));
}

/// An `undo` whose removals keep failing still ends the flow `failed` (what
/// it could not take back says `kept:` on its step), instead of leaving it `applying` for ever.
#[tokio::test]
async fn an_undo_that_cannot_finish_still_ends_the_flow() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("v");
    world.lock().removal_errors.insert(flow.clone());
    seed(h.pool(), ws, &flow, true).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    let (status, pending, _) = flow_status(h.pool(), &flow).await;
    assert_eq!(status, "failed", "the flow is not left applying");
    assert_eq!(pending, 0);
    let (state, error) = step(h.pool(), &flow, 5).await;
    assert_eq!(state, "done");
    assert!(
        error.as_deref().is_some_and(|e| e.starts_with("kept:")),
        "{error:?}"
    );
    assert_eq!(
        world.objects_of(&flow),
        the_plans_objects(),
        "kept, and said so"
    );
}

/// A step that cannot even begin (its given value is missing) fails the
/// flow with its reason written on the step, as a refused action does.
#[tokio::test]
async fn a_missing_value_fails_its_step_and_says_why() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("m");
    let principal = Principal::Account {
        account: AccountId::new(),
        session: SessionId::new(),
    };
    seed_as(h.pool(), ws, &flow, false, &principal, None).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    let (state, error) = step(h.pool(), &flow, 6).await;
    assert_eq!(state, "failed");
    assert!(
        error.as_deref().is_some_and(|e| e.contains("SECRET")),
        "{error:?}"
    );
    assert_eq!(
        world.objects_of(&flow),
        kept_by_undo(),
        "undo took back what it made"
    );
}

/// A given value is sent as text (`literal: true`), so one containing `${{`
/// is never read as a reference; the reference the plan makes is not literal (the control).
#[tokio::test]
async fn a_given_value_is_sent_as_text_never_as_a_reference() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("l");
    let principal = Principal::Account {
        account: AccountId::new(),
        session: SessionId::new(),
    };
    let tricky = "pa${{ shop-db.url }}ss";
    seed_as(h.pool(), ws, &flow, false, &principal, Some(tricky)).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Succeeded);
    let app = world.app_of(&flow).unwrap();
    assert_eq!(
        world
            .variable_of(&flow, "SECRET")
            .map(|(v, _)| v)
            .as_deref(),
        Some(tricky)
    );
    let literal = world.lock().literal.clone();
    assert!(
        literal.contains(&(app.clone(), "SECRET".to_owned())),
        "{literal:?}"
    );
    assert!(
        !literal.contains(&(app.clone(), "DATABASE_URL".to_owned())),
        "the control: a reference stays a reference"
    );
    // A given value is a secret (write-only); the reference is not.
    let secret = world.lock().secret_kind.clone();
    assert!(
        secret.contains(&(app.clone(), "SECRET".to_owned())),
        "{secret:?}"
    );
    assert!(
        !secret.contains(&(app, "DATABASE_URL".to_owned())),
        "the control: {secret:?}"
    );
}

/// The suite with a second principal, refused `deployments:create`: what
/// the flow made before the deploy stays for a retry, the deploy is refused with its reason, no
/// deployment starts.
#[tokio::test]
async fn a_second_principal_without_the_deploy_permission_deploys_nothing() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let bob = AccountId::new();
    world.lock().no_deploy.insert(bob);
    let flow = flow_id("p");
    let principal = Principal::Account {
        account: bob,
        session: SessionId::new(),
    };
    seed_as(h.pool(), ws, &flow, false, &principal, Some(GIVEN)).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    assert_eq!(world.deployments_of(&flow), 0);
    let (state, error) = step(h.pool(), &flow, 9).await;
    assert_eq!(state, "failed");
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("deployments:create")),
        "{error:?}"
    );
    assert_eq!(world.objects_of(&flow), the_plans_objects());
    // The control: the same plan as someone who may deploy, deploys.
    let control = flow_id("pc");
    seed(h.pool(), ws, &control, false).await;
    assert_eq!(run_to_end(&h, ws, &control, 1).await, Status::Succeeded);
    assert_eq!(world.deployments_of(&control), 1);
}

/// The key that created the flow is revoked once the `project` step
/// made its project (the world ends it mid-run). The next step is refused with the reason, the
/// flow fails, and `undo` takes back the project; also when the process crashes at the next step
/// (before it, before its commit, after it). The control: a flow whose key stays live succeeds.
#[tokio::test]
async fn a_credential_that_ends_mid_run_stops_the_next_step_and_undoes() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let mut cases: Vec<Option<Point>> = vec![None];
    cases.extend(POINTS.map(Some));
    for point in &cases {
        let case = format!("environment {point:?}");
        let flow = flow_id("e");
        seed(h.pool(), ws, &flow, false).await;
        let key = format!("key_{flow}");
        set_credential(h.pool(), &flow, &key).await;
        world
            .lock()
            .end_after_project
            .insert(flow.clone(), key.clone());
        let status = run(&h, ws, &flow, point.map(|p| ("environment", p))).await;
        assert_eq!(status, Status::Failed, "{case}");
        assert_eq!(step(h.pool(), &flow, 2).await.0, "undone", "{case}");
        let (state, error) = step(h.pool(), &flow, 3).await;
        assert_eq!(state, "failed", "{case}");
        assert!(
            error.as_deref().is_some_and(|e| e.contains("revoked")),
            "{case}: {error:?}"
        );
        assert_eq!(world.objects_of(&flow), kept_by_undo(), "{case}");
        assert_eq!(world.deployments_of(&flow), 0, "{case}");
    }
    let control = flow_id("ec");
    seed(h.pool(), ws, &control, false).await;
    set_credential(h.pool(), &control, "key_live").await;
    assert_eq!(run_to_end(&h, ws, &control, 1).await, Status::Succeeded);
    assert_eq!(world.objects_of(&control), the_plans_objects());
}

/// `undo` keeps the workspace's public connection, and a retry
/// resolves a connection that is gone since (disconnected after the failure) again: it makes one
/// anew instead of building on the one that is gone. The control: what else the flow made was
/// taken back.
#[tokio::test]
async fn a_retry_resolves_a_connection_that_is_gone_again() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("g");
    seed(h.pool(), ws, &flow, true).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    assert_eq!(
        world.objects_of(&flow),
        kept_by_undo(),
        "the connection stays"
    );
    assert_eq!(step(h.pool(), &flow, 1).await.0, "done");
    for seq in [2, 3, 4, 5] {
        assert_eq!(
            step(h.pool(), &flow, seq).await.0,
            "undone",
            "the control: {seq}"
        );
    }
    // Someone disconnects it meanwhile.
    let first = object_of(h.pool(), &flow, 1).await.unwrap();
    assert!(world.lock().objects.remove(&first).is_some());
    world.lock().boom_fixed.insert(flow.clone());
    retry_as_create_does(h.pool(), &flow, 2).await;
    give(h.pool(), &flow, GIVEN).await;
    assert_eq!(run_to_end(&h, ws, &flow, 2).await, Status::Succeeded);
    assert_eq!(world.objects_of(&flow), the_plans_objects());
    let second = object_of(h.pool(), &flow, 1).await.unwrap();
    assert_ne!(second, first, "a connection made anew");
}

/// A deploy the run may not make reads no head from the
/// repository. The control: one that may, reads it.
#[tokio::test]
async fn a_refused_deploy_reads_no_head() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let bob = AccountId::new();
    world.lock().no_deploy.insert(bob);
    let flow = flow_id("hb");
    let principal = Principal::Account {
        account: bob,
        session: SessionId::new(),
    };
    seed_as(h.pool(), ws, &flow, false, &principal, Some(GIVEN)).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    let heads = world.lock().heads.clone();
    assert!(!heads.contains(&Some(bob)), "{heads:?}");
    let alice = AccountId::new();
    let control = flow_id("ha");
    let principal = Principal::Account {
        account: alice,
        session: SessionId::new(),
    };
    seed_as(h.pool(), ws, &control, false, &principal, Some(GIVEN)).await;
    assert_eq!(run_to_end(&h, ws, &control, 1).await, Status::Succeeded);
    let heads = world.lock().heads.clone();
    assert!(heads.contains(&Some(alice)), "the control: {heads:?}");
}

/// `undo` keeps the app a deployment the flow did not start uses
/// (and says so); the flow's other objects are taken back (the control).
#[tokio::test]
async fn undo_keeps_a_resource_someone_else_deploys() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("b");
    world.lock().busy.insert(flow.clone());
    seed(h.pool(), ws, &flow, true).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    let (state, error) = step(h.pool(), &flow, 5).await;
    assert_eq!(state, "done", "the app stays");
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.starts_with("kept:") && e.contains("deployment")),
        "{error:?}"
    );
    assert!(world.app_of(&flow).is_some());
    assert_eq!(step(h.pool(), &flow, 4).await.0, "undone", "the control");
    let result = result_of(h.pool(), &flow).await.unwrap();
    assert!(
        result["kept"]
            .as_array()
            .is_some_and(|k| k.iter().any(|e| e["op"] == "create_resource")),
        "{result}"
    );
}

/// What `undo` keeps is on the flow's result, with why: the
/// public connection and a project that still holds resources, here one the flow did not make
/// (no longer kept silently: its step says so too). The control: what it took back is on the result as removed.
#[tokio::test]
async fn undo_says_what_it_kept_and_why() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    world.lock().holds_others = true;
    let flow = flow_id("o");
    seed(h.pool(), ws, &flow, true).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    let result = result_of(h.pool(), &flow).await.unwrap();
    let kept: Vec<String> = result["kept"]
        .as_array()
        .unwrap_or_else(|| panic!("{result}"))
        .iter()
        .filter_map(|k| k["op"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(kept, ["create_project", "ensure_connection"], "{result}");
    let (state, error) = step(h.pool(), &flow, 2).await;
    assert_eq!(state, "done");
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.starts_with("kept:") && e.contains("holds")),
        "{error:?}"
    );
    let removed: Vec<String> = result["removed"]
        .as_array()
        .unwrap_or_else(|| panic!("{result}"))
        .iter()
        .filter_map(|k| k["op"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        removed,
        ["create_resource", "create_database", "create_environment"],
        "the control: {result}"
    );
}

/// A deploy that cannot begin (its operation names no source)
/// fails with the reason written on its step and a diagnosis, as a refused deploy does. The
/// control: the same plan with its source deploys.
#[tokio::test]
async fn a_deploy_that_cannot_begin_says_why_on_its_step() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("n");
    let mut ops = operations(false);
    ops[8]["input"] = json!({});
    let principal = Principal::Account {
        account: AccountId::new(),
        session: SessionId::new(),
    };
    seed_ops(h.pool(), ws, &flow, &ops, &principal, Some(GIVEN)).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    let (state, error) = step(h.pool(), &flow, 9).await;
    assert_eq!(state, "failed");
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("no resource or source")),
        "{error:?}"
    );
    let (status, _, diagnosis) = flow_status(h.pool(), &flow).await;
    assert_eq!(status, "failed");
    assert_eq!(diagnosis.unwrap()["step"], "deploy");
    assert_eq!(world.deployments_of(&flow), 0);
    let control = flow_id("nc");
    seed(h.pool(), ws, &control, false).await;
    assert_eq!(run_to_end(&h, ws, &control, 1).await, Status::Succeeded);
}

/// `undo` reads the kind of the connection the flow made. One
/// that holds a credential (kind `token`) is taken back; the workspace's public
/// connection (kind `none`) stays. The control: the same failure with a public connection keeps
/// it and says why.
#[tokio::test]
async fn undo_takes_back_a_connection_that_holds_a_credential() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    let flow = flow_id("t");
    world.lock().credential_connections.insert(flow.clone());
    seed(h.pool(), ws, &flow, true).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    assert_eq!(
        world.objects_of(&flow),
        BTreeMap::new(),
        "the connection that holds a credential is taken back too"
    );
    let (state, _) = step(h.pool(), &flow, 1).await;
    assert_eq!(state, "undone");
    let result = result_of(h.pool(), &flow).await.unwrap();
    assert!(
        result["removed"]
            .as_array()
            .is_some_and(|r| r.iter().any(|e| e["op"] == "ensure_connection")),
        "{result}"
    );
    let control = flow_id("tc");
    seed(h.pool(), ws, &control, true).await;
    assert_eq!(run_to_end(&h, ws, &control, 1).await, Status::Failed);
    assert_eq!(world.objects_of(&control), kept_by_undo(), "the control");
    let result = result_of(h.pool(), &control).await.unwrap();
    assert!(
        result["kept"]
            .as_array()
            .is_some_and(|k| k.iter().any(|e| e["op"] == "ensure_connection")),
        "the control: {result}"
    );
}

/// The step of a connection the flow made holds its kind (the
/// connect action answers it), so `undo` keeps the workspace's public connection for its stated
/// reason without reading the list of connections, which here cannot be read while `undo` runs:
/// before, it read the list and kept the connection as "its kind could not be read". The
/// control: a connection that holds a credential is still taken back, from its step's kind alone.
#[tokio::test]
async fn undo_knows_the_kind_of_the_connection_from_its_step() {
    let Some((h, world, ws)) = harness().await else {
        return;
    };
    {
        let mut w = world.lock();
        w.connect_answers_kind = true;
        w.list_fails_in_undo = true;
    }
    let flow = flow_id("k");
    seed(h.pool(), ws, &flow, true).await;
    assert_eq!(run_to_end(&h, ws, &flow, 1).await, Status::Failed);
    let result = result_of(h.pool(), &flow).await.unwrap();
    let kept: Vec<&Value> = result["kept"]
        .as_array()
        .unwrap_or_else(|| panic!("{result}"))
        .iter()
        .filter(|k| k["op"] == "ensure_connection")
        .collect();
    assert_eq!(kept.len(), 1, "{result}");
    assert_eq!(
        kept[0]["why"], "the workspace's public connection stays: other flows reuse it",
        "{result}"
    );
    assert_eq!(world.objects_of(&flow), kept_by_undo());
    assert_eq!(step(h.pool(), &flow, 1).await, ("done".to_owned(), None));
    assert_eq!(world.lock().list_reads_in_undo, 0, "undo read no list");
    let control = flow_id("kc");
    world.lock().credential_connections.insert(control.clone());
    seed(h.pool(), ws, &control, true).await;
    assert_eq!(run_to_end(&h, ws, &control, 1).await, Status::Failed);
    assert_eq!(
        world.objects_of(&control),
        BTreeMap::new(),
        "the control: the connection that holds a credential is taken back"
    );
    assert_eq!(
        world.lock().list_reads_in_undo,
        0,
        "the control read no list"
    );
}
