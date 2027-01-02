//! Imports end to end (spec 081, A-H60-5), on the assembled app, the fake account provider and its
//! `fake` importer, real Postgres, and the deploy flow: its two actions replaced by recording
//! stand-ins in the app's registry where a test reads what they are given, the real flow on the
//! fake Git host and a fake target for the sentinel sweep.
//!
//! - a project of an account is planned as the deploy flow's input (the stored golden plan's), the
//!   deploy flow plans it as the person, and the row keeps names, never a value;
//! - applying gives the flow exactly that input and the values (given, copied, the source's
//!   defaults); the provider is only read, and asked for values only with `copy_values`; one key
//!   makes one import; a changed plan is refused with the new one; a variable without a value
//!   blocks;
//! - the flow's end settles the import once, however often it is announced;
//! - a project file plans as the same project in an account does;
//! - a planned import not applied within 7 days is discarded, with its event and audit row;
//! - A value copied from the account reaches the deploy flow and no table, event, audit row,
//!   program state or log line;
//! - An apply that stopped between its create and recording its flow is finished by the person who
//!   claimed it, with the input and deploy plan hash the claim stored, never a plan made again
//!   (through the stand-ins and through the real deploy flow); a caller that goes away does not cut
//!   the apply off; a resumed apply gives its import back only when the deploy flow says its plan
//!   changed; a teammate's resend is refused; a flow recorded meanwhile gets no second audit row; a
//!   create without a flow is an error; the assistant never applies.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use base64::Engine as _;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_plugin_account_fake::shared;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::super::{App, Client, app_with, join, unique};
use super::{URL, connect_ok, fake_on, items, owner, tables_holding};

/// The `fake` importer's stored plan for the `small` account's project.
const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../plugins/account-fake/fixtures/imports/fake-project.plan.json"
);
/// The `small` account's fixture (its project's details are what a project file holds).
const SMALL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../plugins/account-fake/fixtures/small.json"
);

type Answer = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// One of the deploy flow's actions, stood in: it records each input and answers what the test
/// sets.
struct StandIn {
    name: &'static str,
    permission: &'static str,
    seen: Arc<Mutex<Vec<Value>>>,
    answer: Answer,
}

#[async_trait]
impl Action for StandIn {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        "A recording stand-in for the deploy flow (tests only)."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }
    fn permission(&self) -> &'static str {
        self.permission
    }
    async fn run(&self, _cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let answer = (self.answer)(&input);
        self.seen.lock().unwrap().push(input);
        Ok(answer)
    }
}

/// What the create stand-in does on its next call instead of its usual answer.
enum Next {
    /// Refuses with this reason at the head of its message, as the deploy flow's refusals read.
    Refuse(&'static str),
    /// Answers without a flow.
    NoFlow,
    /// Says it was `entered`, then waits for `release` before its usual answer.
    Hold {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    },
    /// Records `flow` on `import` first (another try of the import that recorded its flow
    /// meanwhile), then answers as usual.
    Race {
        pool: sqlx::PgPool,
        import: String,
        flow: String,
    },
    /// Records `flow` on `import` (another try recorded it meanwhile), then refuses with
    /// `reason`.
    RaceRefuse {
        pool: sqlx::PgPool,
        import: String,
        flow: String,
        reason: &'static str,
    },
    /// Does the first on this call and the second on the next one.
    Then(Box<Next>, Box<Next>),
}

/// The flow each idempotency key made, by key.
type Made = Arc<Mutex<BTreeMap<String, String>>>;

/// `deploy-flow.create`, stood in: it records each input and makes one flow per idempotency key
/// (the same key answers the same flow, as the deploy flow replays a key), unless the test set
/// what it does next.
struct Create {
    seen: Arc<Mutex<Vec<Value>>>,
    flows: Made,
    next: Arc<Mutex<Option<Next>>>,
}

/// `deploy-flow.list` by idempotency key, stood in: the flow the create stand-in made under the
/// key, as the deploy flow lists a caller's own key.
struct ListByKey {
    seen: Arc<Mutex<Vec<Value>>>,
    flows: Made,
}

#[async_trait]
impl Action for ListByKey {
    fn name(&self) -> &'static str {
        "deploy-flow.list"
    }
    fn description(&self) -> &'static str {
        "A recording stand-in for the deploy flow's list by key (tests only)."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }
    fn permission(&self) -> &'static str {
        "deploy-flow:read"
    }
    async fn run(&self, _cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        self.seen.lock().unwrap().push(input.clone());
        let key = input["idempotency_key"].as_str().unwrap_or_default();
        let flows: Vec<Value> = self
            .flows
            .lock()
            .unwrap()
            .get(key)
            .map(|id| json!({ "id": id, "status": "applying" }))
            .into_iter()
            .collect();
        Ok(json!({ "flows": flows, "next": null }))
    }
}

#[async_trait]
impl Action for Create {
    fn name(&self) -> &'static str {
        "deploy-flow.create"
    }
    fn description(&self) -> &'static str {
        "A recording stand-in for the deploy flow's create (tests only)."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }
    fn permission(&self) -> &'static str {
        "deploy-flow:create"
    }
    async fn run(&self, _cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        self.seen.lock().unwrap().push(input.clone());
        let taken = self.next.lock().unwrap().take();
        let next = match taken {
            Some(Next::Then(now, later)) => {
                *self.next.lock().unwrap() = Some(*later);
                Some(*now)
            }
            other => other,
        };
        match next {
            Some(Next::Refuse(reason)) => {
                return Err(OneError::Conflict(format!(
                    "{reason}: refused by the stand-in"
                )));
            }
            Some(Next::NoFlow) => return Ok(json!({ "status": "running" })),
            Some(Next::Hold { entered, release }) => {
                entered.notify_one();
                release.notified().await;
            }
            Some(Next::Race { pool, import, flow }) => {
                sqlx::query("UPDATE p_accounts.imports SET flow_id = $2 WHERE id = $1")
                    .bind(import)
                    .bind(flow)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            Some(Next::RaceRefuse {
                pool,
                import,
                flow,
                reason,
            }) => {
                sqlx::query("UPDATE p_accounts.imports SET flow_id = $2 WHERE id = $1")
                    .bind(import)
                    .bind(flow)
                    .execute(&pool)
                    .await
                    .unwrap();
                return Err(OneError::Conflict(format!(
                    "{reason}: refused by the stand-in"
                )));
            }
            Some(Next::Then(..)) => unreachable!("one step at a time"),
            None => {}
        }
        let key = input["idempotency_key"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let id = self
            .flows
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| format!("dfl_{}", ulid::Ulid::new()))
            .clone();
        Ok(
            json!({ "flow": id, "status": "running", "poll": format!("/v1/deploy-flow/flows/{id}") }),
        )
    }
}

/// The stand-ins in place and what they saw.
pub(super) struct Flow {
    plans: Arc<Mutex<Vec<Value>>>,
    pub(super) creates: Arc<Mutex<Vec<Value>>>,
    /// The `plan_hash` the plan stand-in answers.
    hash: Arc<Mutex<String>>,
    /// What the create stand-in does on its next call.
    next: Arc<Mutex<Option<Next>>>,
    /// The flow each key made (the create stand-in's).
    made: Made,
    /// What the list stand-in was asked, once [`list_by_key`] put it in place.
    lists: Arc<Mutex<Vec<Value>>>,
}

/// Puts the stand-ins in the app's registry in place of the deploy flow's own actions.
pub(super) fn stand_in(app: &App) -> Flow {
    let flow = Flow {
        plans: Arc::new(Mutex::new(Vec::new())),
        creates: Arc::new(Mutex::new(Vec::new())),
        hash: Arc::new(Mutex::new("d".repeat(64))),
        next: Arc::new(Mutex::new(None)),
        made: Arc::new(Mutex::new(BTreeMap::new())),
        lists: Arc::new(Mutex::new(Vec::new())),
    };
    let hash = flow.hash.clone();
    // A variable the input gives a value is one the plan sets from the given value, as the real
    // flow plans it.
    let plan: Answer = Arc::new(move |input: &Value| {
        let operations: Vec<Value> = input["variables"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, from)| *from == "given")
            .map(|(name, _)| {
                json!({ "op": "set_variable", "subject": name, "input": { "value": "${given}" } })
            })
            .collect();
        json!({ "flow": "dfl_01standinplan", "plan_hash": *hash.lock().unwrap(),
                "blocked": false, "operations": operations, "findings": [] })
    });
    app.assembled.state.actions.register([
        Arc::new(StandIn {
            name: "deploy-flow.plan",
            permission: "deploy-flow:read",
            seen: flow.plans.clone(),
            answer: plan,
        }) as Arc<dyn Action>,
        Arc::new(Create {
            seen: flow.creates.clone(),
            flows: flow.made.clone(),
            next: flow.next.clone(),
        }) as Arc<dyn Action>,
    ]);
    flow
}

/// Puts the list-by-key stand-in in place too: the deploy flow then answers which flow a key made
/// (without it, the real list finds none of the create stand-in's flows).
fn list_by_key(app: &App, flow: &Flow) {
    app.assembled.state.actions.register([Arc::new(ListByKey {
        seen: flow.lists.clone(),
        flows: flow.made.clone(),
    }) as Arc<dyn Action>]);
}

/// Puts an import back as an apply leaves it that stopped after its create committed, before it
/// recorded its flow: `applying`, without a flow.
async fn stopped_before_recording(app: &App, id: &str) {
    sqlx::query(
        "UPDATE p_accounts.imports SET state = 'applying', flow_id = NULL, finished_at = NULL
          WHERE id = $1",
    )
    .bind(id)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// The audit rows of `action` on import `id`.
async fn audits_of(app: &App, id: &str, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM one_audit WHERE action = $1 AND target = $2")
        .bind(action)
        .bind(id)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// The import's state and flow.
async fn state_and_flow(client: &mut Client, id: &str) -> (Value, Value) {
    let got = import(client, id).await;
    (got["state"].clone(), got["flow"].clone())
}

/// The found item `key` of `connection`: its id.
pub(super) async fn item_id(client: &mut Client, connection: &str, key: &str) -> String {
    let found = items(client, connection, "").await;
    found
        .iter()
        .find(|i| i["key"] == key)
        .unwrap_or_else(|| panic!("no {key}: {found:?}"))["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

pub(super) async fn plan(client: &mut Client, body: Value) -> (StatusCode, Value) {
    client
        .call(Method::POST, "/v1/accounts/imports", Some(body))
        .await
}

pub(super) async fn apply(
    client: &mut Client,
    import: &str,
    body: Value,
    key: Option<&str>,
) -> (StatusCode, Value) {
    let headers: Vec<(&str, &str)> = key.map(|k| ("Idempotency-Key", k)).into_iter().collect();
    client
        .call_with(
            Method::POST,
            &format!("/v1/accounts/imports/{import}/apply"),
            Some(body),
            &headers,
        )
        .await
}

pub(super) async fn import(client: &mut Client, id: &str) -> Value {
    let (status, got) = client
        .call(Method::GET, &format!("/v1/accounts/imports/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    got
}

/// A team with the fake account `small` connected and its project planned: the owner, the team,
/// the project's item and the plan.
async fn planned(app: &App, tag: &str) -> (Client, WorkspaceId, String, Value) {
    let (mut alice, ws) = owner(app, tag).await;
    let connection = connect_ok(&mut alice, "small").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let item = item_id(&mut alice, &connection, "app.project:prj-1").await;
    shared().reset(ws);
    let (status, planned) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{planned}");
    (alice, ws, item, planned)
}

fn id_and_hash(planned: &Value) -> (String, String) {
    (
        planned["import"].as_str().unwrap().to_owned(),
        planned["plan_hash"].as_str().unwrap().to_owned(),
    )
}

fn codes(findings: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = findings
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["code"].as_str().unwrap().to_owned(),
                f["subject"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    out.sort();
    out
}

async fn events_of(app: &App, ws: WorkspaceId, id: &str, kind: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE topic = $1 AND event_type = $2 AND data->>'id' = $3
          ORDER BY seq",
    )
    .bind(format!("accounts:{ws}"))
    .bind(kind)
    .bind(id)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The `fake` plan of the `small` account's project is the stored golden plan's flow input,
/// unmapped features and findings; the deploy flow plans it as the person (the recording stand-in
/// got exactly the flow input); the provider was read once, without values; the row keeps the plan,
/// and the source's default value is in no table (control: its name is).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_of_an_account_is_planned_as_the_deploy_flows_input() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, ws, _, planned) = planned(&app, "imp-plan").await;
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(GOLDEN).unwrap()).unwrap();
    assert_eq!(planned["flow_input"], golden["flow_input"], "{planned}");
    assert_eq!(planned["unmapped"], golden["unmapped"]);
    assert_eq!(codes(&planned["findings"]), codes(&golden["findings"]));
    assert_eq!(
        planned["variables"],
        json!([
            { "name": "DATABASE_URL", "secret_like": true, "has_default": false },
            { "name": "NEXT_PUBLIC_SITE", "secret_like": false, "has_default": true }
        ])
    );
    assert_eq!(planned["state"], "planned");
    assert_eq!(planned["blocked"], false);
    assert_eq!(planned["values_copyable"], true);
    assert_eq!(planned["source"]["item_key"], "app.project:prj-1");
    assert_eq!(planned["source"]["provider"], "fake");
    assert_eq!(planned["not_done"].as_array().unwrap().len(), 3);
    // The deploy flow's plan, made from exactly the flow input.
    assert_eq!(planned["deploy_plan"]["plan_hash"], "d".repeat(64));
    assert_eq!(
        *flow.plans.lock().unwrap(),
        vec![planned["flow_input"].clone()]
    );
    // The provider: one describe, without values; reads only.
    let calls = shared().calls(ws);
    assert_eq!(calls.iter().filter(|c| c.op == "describe").count(), 1);
    assert!(
        calls.iter().all(|c| !c.values && c.method == "GET"),
        "{calls:?}"
    );
    // The row keeps the plan.
    let (id, hash) = id_and_hash(&planned);
    let got = import(&mut alice, &id).await;
    assert_eq!(got["state"], "planned");
    assert_eq!(got["plan_hash"], hash.as_str());
    assert_eq!(got["plan"]["flow_input"], planned["flow_input"]);
    assert_eq!(got["project"], "shop");
    // Names, never a value: the source's default is in no table; its name is in the row.
    assert_eq!(
        tables_holding(&app, "https://shop.example.test").await,
        [] as [String; 0]
    );
    assert!(
        tables_holding(&app, "NEXT_PUBLIC_SITE")
            .await
            .contains(&"p_accounts.imports".to_owned()),
        "control: the variable's name is kept"
    );
    // One event, the topic's fields only.
    let events = events_of(&app, ws, &id, "accounts.import_planned").await;
    assert_eq!(events.len(), 1);
    let mut fields: Vec<&String> = events[0].as_object().unwrap().keys().collect();
    fields.sort();
    assert_eq!(fields, ["at", "id", "name", "provider", "state"]);
    assert_eq!(
        (&events[0]["provider"], &events[0]["name"]),
        (&json!("fake"), &json!("shop"))
    );
}

/// A-H60-5: the create stand-in receives exactly the flow input, the deploy plan's hash, the values
/// (the given one and the source's default) and the import's id as its key; the provider is read
/// without values (control: once with them under `copy_values`) and never written; one key twice
/// makes one import, and another body with it is refused; the values are in no table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applying_gives_the_flow_its_input_and_the_values_once_per_key() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, ws, item, planned) = planned(&app, "imp-apply").await;
    let (id, hash) = id_and_hash(&planned);
    shared().reset(ws);
    let value = format!("given-value-{}", ulid::Ulid::new());
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": value } });
    let (status, applied) = apply(&mut alice, &id, body.clone(), Some("imp-key-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    assert_eq!(applied["state"], "applying");
    let flow_id = applied["flow"].as_str().unwrap().to_owned();
    assert!(flow_id.starts_with("dfl_"), "{applied}");
    let creates = flow.creates.lock().unwrap().clone();
    assert_eq!(creates.len(), 1);
    let mut want = planned["flow_input"].clone();
    want["plan_hash"] = json!("d".repeat(64));
    want["values"] =
        json!({ "DATABASE_URL": value, "NEXT_PUBLIC_SITE": "https://shop.example.test" });
    want["idempotency_key"] = json!(id);
    assert_eq!(creates[0], want);
    let calls = shared().calls(ws);
    assert_eq!(calls.iter().filter(|c| c.op == "describe").count(), 1);
    assert!(
        calls.iter().all(|c| !c.values && c.method == "GET"),
        "{calls:?}"
    );
    assert_eq!(
        events_of(&app, ws, &id, "accounts.import_started")
            .await
            .len(),
        1
    );

    // The same key and body: the same import, no second create.
    let (status, again) = apply(&mut alice, &id, body.clone(), Some("imp-key-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["flow"], flow_id.as_str());
    assert_eq!(flow.creates.lock().unwrap().len(), 1, "one key, one import");
    // The same key with another body is refused, as is another apply of the import.
    let other = json!({ "plan_hash": hash,
                        "values": { "DATABASE_URL": value, "NEXT_PUBLIC_SITE": "other" } });
    let (status, refused) = apply(&mut alice, &id, other, Some("imp-key-1")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "idempotency_mismatch");
    let (status, refused) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "import_state");
    assert_eq!(flow.creates.lock().unwrap().len(), 1);
    assert_eq!(tables_holding(&app, &value).await, [] as [String; 0]);

    // Control: `copy_values` reads the project once with its values, which reach the create.
    let (status, second) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let (second_id, second_hash) = id_and_hash(&second);
    shared().reset(ws);
    let (status, copied) = apply(
        &mut alice,
        &second_id,
        json!({ "plan_hash": second_hash, "copy_values": true }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{copied}");
    let calls = shared().calls(ws);
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.op == "describe" && c.values)
            .count(),
        1,
        "{calls:?}"
    );
    assert!(calls.iter().all(|c| c.method == "GET"));
    let creates = flow.creates.lock().unwrap().clone();
    assert_eq!(
        creates[1]["values"]["DATABASE_URL"],
        "postgres://shop:small-fixture-value@db.example.test/shop"
    );
    assert_eq!(
        tables_holding(&app, "small-fixture-value").await,
        [] as [String; 0]
    );
}

/// A plan that changed since it was confirmed is refused with the new plan, which the row keeps,
/// and nothing is created; a variable without a value blocks the apply, by name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_or_blocked_plan_creates_nothing() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, _, _, planned) = planned(&app, "imp-changed").await;
    let (id, hash) = id_and_hash(&planned);
    // A variable without a value (no default, nothing copied): blocked, by name.
    let (status, blocked) = apply(&mut alice, &id, json!({ "plan_hash": hash }), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{blocked}");
    assert_eq!(blocked["reason"], "plan_blocked");
    assert_eq!(
        codes(&blocked["findings"]),
        [(
            "variable.value_needed".to_owned(),
            "DATABASE_URL".to_owned()
        )]
    );
    assert_eq!(blocked["findings"][0]["level"], "blocker");
    // The deploy flow plans otherwise now (the repository moved on).
    *flow.hash.lock().unwrap() = "e".repeat(64);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, changed) = apply(&mut alice, &id, body, Some("imp-changed-1")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{changed}");
    assert_eq!(changed["reason"], "plan_changed");
    let new_hash = changed["plan"]["plan_hash"].as_str().unwrap().to_owned();
    assert_ne!(new_hash, hash);
    assert_eq!(changed["plan"]["deploy_plan"]["plan_hash"], "e".repeat(64));
    assert!(flow.creates.lock().unwrap().is_empty(), "nothing created");
    let got = import(&mut alice, &id).await;
    assert_eq!(
        (&got["state"], &got["plan_hash"]),
        (&json!("planned"), &json!(new_hash))
    );
    // The new plan, confirmed, applies (the refused try kept no key).
    let body = json!({ "plan_hash": new_hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body, Some("imp-changed-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    assert_eq!(flow.creates.lock().unwrap().len(), 1);
}

/// An apply that stopped after its create but before recording its flow (the row put back as that
/// stop leaves it) is finished by the person who claimed it, sending the same body again, with its
/// key or without one. The create is given the flow input and deploy `plan_hash` the claim stored,
/// never a plan made again (the deploy flow plans otherwise once the flow made the project), and
/// answers the same flow. A teammate's resend, with the key or without, is `409 import_state` and
/// leaves the import as it was; so is another body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_stopped_before_its_flow_was_recorded_is_finished_by_its_claimer() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, _, item, planned) = planned(&app, "imp-resume").await;
    let mut bob = join(&app, &mut alice, &unique("imp-resume-bob"), "admin").await;
    let (id, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body.clone(), Some("imp-resume-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    let made = applied["flow"].as_str().unwrap().to_owned();
    // The flow made the project: the deploy flow plans otherwise now.
    *flow.hash.lock().unwrap() = "e".repeat(64);
    stopped_before_recording(&app, &id).await;
    let stopped = (json!("applying"), Value::Null);
    for key in [Some("imp-resume-1"), None] {
        let (status, refused) = apply(&mut bob, &id, body.clone(), key).await;
        assert_eq!(status, StatusCode::CONFLICT, "{key:?}: {refused}");
        assert_eq!(refused["reason"], "import_state", "{key:?}: {refused}");
        assert_eq!(state_and_flow(&mut alice, &id).await, stopped, "{key:?}");
    }
    let (status, resumed) = apply(&mut alice, &id, body, Some("imp-resume-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["flow"], made.as_str(), "the flow the create made");
    let creates = flow.creates.lock().unwrap().clone();
    assert_eq!(creates.len(), 2, "the teammate's resends created nothing");
    assert_eq!(
        creates[1], creates[0],
        "what the claim stored, values included"
    );
    assert_eq!(creates[1]["plan_hash"], "d".repeat(64));
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), json!(made))
    );

    // Without a key: another body is refused; the same body finishes it.
    *flow.hash.lock().unwrap() = "d".repeat(64);
    let (status, second) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let (second_id, second_hash) = id_and_hash(&second);
    let body = json!({ "plan_hash": second_hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &second_id, body.clone(), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    let made = applied["flow"].as_str().unwrap().to_owned();
    *flow.hash.lock().unwrap() = "e".repeat(64);
    stopped_before_recording(&app, &second_id).await;
    let other = json!({ "plan_hash": second_hash,
                        "values": { "DATABASE_URL": "v", "NEXT_PUBLIC_SITE": "x" } });
    let (status, refused) = apply(&mut alice, &second_id, other, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "import_state", "{refused}");
    let (status, resumed) = apply(&mut alice, &second_id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["flow"], made.as_str());
    assert_eq!(flow.creates.lock().unwrap().len(), 4);
}

/// A resumed apply gives its import back only when the deploy flow refuses its plan as changed,
/// since its key then made nothing. After any other refusal the import stays `applying`, as a flow
/// its key made may be running, and the next resend finds it. A plan refused as changed is asked
/// once more first: given back when the deploy flow refuses it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_apply_gives_its_import_back_only_when_its_plan_changed() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, ws, _, planned) = planned(&app, "imp-back").await;
    let (id, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body.clone(), Some("imp-back-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    stopped_before_recording(&app, &id).await;
    let planned_events = || events_of(&app, ws, &id, "accounts.import_planned");
    assert_eq!(planned_events().await.len(), 1);

    *flow.next.lock().unwrap() = Some(Next::Refuse("upstream_unavailable"));
    let (status, refused) = apply(&mut alice, &id, body.clone(), Some("imp-back-1")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), Value::Null),
        "kept: a flow may be running"
    );
    assert_eq!(planned_events().await.len(), 1);

    *flow.next.lock().unwrap() = Some(Next::Then(
        Box::new(Next::Refuse("plan_changed")),
        Box::new(Next::Refuse("plan_changed")),
    ));
    let before = flow.creates.lock().unwrap().len();
    let (status, refused) = apply(&mut alice, &id, body, Some("imp-back-1")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "plan_changed", "{refused}");
    assert_eq!(
        flow.creates.lock().unwrap().len(),
        before + 2,
        "asked once more before giving it back"
    );
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("planned"), Value::Null),
        "given back: nothing was made"
    );
    assert_eq!(planned_events().await.len(), 2);
    assert_eq!(
        audits_of(&app, &id, "accounts.imports.apply_refused").await,
        1
    );
}

/// A resend races the first try, which runs on after its caller left. When the resend's create
/// plans after the first try's flow made the project, the deploy flow refuses it as changed; the
/// first create has committed by then, so asked once more under the same key it answers that flow,
/// and nothing is given back. When the first try recorded its flow meanwhile and the deploy flow
/// refuses the resend twice, giving back changes nothing and the recorded flow is the answer, not
/// the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resend_that_races_the_first_try_answers_its_flow() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, _, item, planned) = planned(&app, "imp-reraced").await;
    let (id, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body.clone(), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    let made = applied["flow"].as_str().unwrap().to_owned();
    stopped_before_recording(&app, &id).await;
    *flow.next.lock().unwrap() = Some(Next::Refuse("plan_changed"));
    let (status, resumed) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["flow"], made.as_str(), "{resumed}");
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), json!(made))
    );
    assert_eq!(
        flow.creates.lock().unwrap().len(),
        3,
        "the first try's, the refused one, the one asked again"
    );
    assert_eq!(
        audits_of(&app, &id, "accounts.imports.apply_refused").await,
        0
    );

    let (status, second) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let (id, hash) = id_and_hash(&second);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body.clone(), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    let made = applied["flow"].as_str().unwrap().to_owned();
    stopped_before_recording(&app, &id).await;
    *flow.next.lock().unwrap() = Some(Next::Then(
        Box::new(Next::RaceRefuse {
            pool: app.inspect().clone(),
            import: id.clone(),
            flow: made.clone(),
            reason: "plan_changed",
        }),
        Box::new(Next::Refuse("plan_changed")),
    ));
    let (status, resumed) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(
        resumed["flow"],
        made.as_str(),
        "the flow recorded meanwhile"
    );
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), json!(made)),
        "not given back"
    );
    assert_eq!(
        audits_of(&app, &id, "accounts.imports.apply_refused").await,
        0
    );
}

/// The mirrored order of the race above. A resend's create commits first (its flow makes the
/// project), so the first try's create, planned before, is refused as changed; given back then, the
/// import would be `planned` while the resend's flow runs, and the resend's `record_flow` would
/// find nothing to record. A first try's create refused as changed is asked once more under the
/// same key too, which answers the flow the resend made, and nothing is given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_try_whose_create_raced_a_resend_answers_its_flow() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, ws, _, planned) = planned(&app, "imp-mirrored").await;
    let (id, hash) = id_and_hash(&planned);
    // The resend's create committed under the import's key before the first try's create ran.
    let resends = format!("dfl_{}", ulid::Ulid::new());
    flow.made
        .lock()
        .unwrap()
        .insert(id.clone(), resends.clone());
    *flow.next.lock().unwrap() = Some(Next::Refuse("plan_changed"));
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    assert_eq!(applied["flow"], resends.as_str(), "{applied}");
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), json!(resends)),
        "not given back: the resend's flow is the import's"
    );
    assert_eq!(
        flow.creates.lock().unwrap().len(),
        2,
        "the refused create, the one asked again"
    );
    assert_eq!(
        audits_of(&app, &id, "accounts.imports.apply_refused").await,
        0
    );
    assert_eq!(
        events_of(&app, ws, &id, "accounts.import_planned")
            .await
            .len(),
        1,
        "never planned again"
    );
}

/// A resend first asks the deploy flow, as the account that took the import, which flow the
/// import's key made, and records it without reading the source, so a connection disconnected since
/// (as revoked, unreachable or out of budget) does not hold the import `applying`: no create, no
/// provider call. Control: an import whose key made no flow (its create answered none) reads the
/// source again, which the disconnected connection refuses, and stays as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resend_records_the_flow_its_key_made_without_reading_the_source() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    list_by_key(&app, &flow);
    let (mut alice, ws, item, planned) = planned(&app, "imp-keyed").await;
    let (id, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body.clone(), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    let made = applied["flow"].as_str().unwrap().to_owned();
    stopped_before_recording(&app, &id).await;
    // The control's import: its create answered no flow, so its key made none.
    let (status, other) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    let (other_id, other_hash) = id_and_hash(&other);
    let other_body = json!({ "plan_hash": other_hash, "values": { "DATABASE_URL": "v" } });
    *flow.next.lock().unwrap() = Some(Next::NoFlow);
    let (status, _) = apply(&mut alice, &other_id, other_body.clone(), None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    // The connection goes.
    let connection = planned["source"]["connection"].as_str().unwrap();
    let (status, gone) = alice
        .call(Method::DELETE, &format!("/v1/accounts/{connection}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    shared().reset(ws);
    let creates = flow.creates.lock().unwrap().len();

    let (status, resumed) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["flow"], made.as_str(), "{resumed}");
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), json!(made))
    );
    assert_eq!(flow.creates.lock().unwrap().len(), creates, "no create");
    assert!(shared().calls(ws).is_empty(), "the source was not read");
    assert_eq!(
        flow.lists.lock().unwrap().last(),
        Some(&json!({ "idempotency_key": id }))
    );
    assert_eq!(audits_of(&app, &id, "accounts.imports.flow").await, 2);

    let (status, refused) = apply(&mut alice, &other_id, other_body, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "the control: {refused}");
    assert_eq!(refused["reason"], "disconnected", "{refused}");
    assert_eq!(
        state_and_flow(&mut alice, &other_id).await,
        (json!("applying"), Value::Null)
    );
    assert_eq!(flow.creates.lock().unwrap().len(), creates);
}

/// A caller that goes away while the create runs (its request dropped) does not cut the apply off
/// between the create and recording its flow; the same key and body then answer that flow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_whose_caller_went_away_still_records_its_flow() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, _, _, planned) = planned(&app, "imp-gone").await;
    let (id, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *flow.next.lock().unwrap() = Some(Next::Hold {
        entered: entered.clone(),
        release: release.clone(),
    });
    tokio::select! {
        (status, answered) = apply(&mut alice, &id, body.clone(), Some("imp-gone-1")) => {
            panic!("answered while the create was held: {status} {answered}");
        }
        () = entered.notified() => {}
    }
    // The request is dropped while the create runs; then the create answers.
    release.notify_one();
    let deadline = tokio::time::Instant::now() + crate::e2e::GIVE_UP;
    let recorded = loop {
        let (state, recorded) = state_and_flow(&mut alice, &id).await;
        if let Some(recorded) = recorded.as_str() {
            break recorded.to_owned();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the apply was cut off: {state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(flow.creates.lock().unwrap().len(), 1);
    let (status, again) = apply(&mut alice, &id, body, Some("imp-gone-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["flow"], recorded.as_str());
    assert_eq!(flow.creates.lock().unwrap().len(), 1, "no second create");
}

/// Recording an apply's flow writes its audit row only when it recorded it. Control: an apply's
/// flow has one audit row. Here another try of the import recorded its flow while the create ran
/// (the stand-in writes it): the apply answers that flow, and writes no audit row for a flow it did
/// not record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flow_recorded_meanwhile_gets_no_audit_row_of_another() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, _, item, planned) = planned(&app, "imp-race").await;
    let (control, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &control, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    assert_eq!(audits_of(&app, &control, "accounts.imports.flow").await, 1);

    let (status, raced) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{raced}");
    let (id, hash) = id_and_hash(&raced);
    let other = format!("dfl_{}", ulid::Ulid::new());
    *flow.next.lock().unwrap() = Some(Next::Race {
        pool: app.inspect().clone(),
        import: id.clone(),
        flow: other.clone(),
    });
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    assert_eq!(
        applied["flow"],
        other.as_str(),
        "the flow recorded first stays"
    );
    assert_eq!(audits_of(&app, &id, "accounts.imports.flow").await, 0);
}

/// A create that answers no flow is an error, never recorded as an empty flow id. The import stays
/// `applying` without a flow (the create may have made one), and its claimer's resend of the same
/// body finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_that_answers_no_flow_is_an_error() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, _, _, planned) = planned(&app, "imp-noflow").await;
    let (id, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    *flow.next.lock().unwrap() = Some(Next::NoFlow);
    let (status, failed) = apply(&mut alice, &id, body.clone(), None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{failed}");
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), Value::Null)
    );
    let (status, resumed) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    let made = resumed["flow"].as_str().unwrap().to_owned();
    assert!(made.starts_with("dfl_"), "{resumed}");
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applying"), json!(made))
    );
}

/// The assistant is offered `accounts.imports.apply` (without its values), but the deploy flow
/// refuses the assistant a create, so the apply refuses it first: nothing is claimed, announced or
/// created. Control: the person applies it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_assistant_never_applies_an_import() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, ws, _, planned) = planned(&app, "imp-assistant").await;
    let (id, hash) = id_and_hash(&planned);
    let state = &app.assembled.state;
    let action = state.actions.get("accounts.imports.apply").unwrap();
    assert!(
        ever_one_plugin_api::schema::offered_schema(&action.input_schema()).is_some(),
        "the assistant is offered the apply"
    );
    let account: String = sqlx::query_scalar(
        "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let cx = ActionContext {
        principal: Principal::Assistant {
            on_behalf_of: account.parse().unwrap(),
            team_sso: false,
        },
        workspace: ws,
    };
    let body = json!({ "import": id, "plan_hash": hash, "copy_values": true });
    let refused = ever_one_plugin_api::invoke(
        &state.actions,
        &state.tenancy,
        &cx,
        "accounts.imports.apply",
        body,
    )
    .await;
    match refused {
        Err(OneError::Forbidden(why)) => assert!(why.contains("apply it yourself"), "{why}"),
        other => panic!("the assistant's apply: {other:?}"),
    }
    assert!(flow.creates.lock().unwrap().is_empty(), "nothing created");
    assert_eq!(import(&mut alice, &id).await["state"], "planned");
    assert_eq!(
        events_of(&app, ws, &id, "accounts.import_started").await,
        [] as [serde_json::Value; 0]
    );
    let (status, applied) = apply(
        &mut alice,
        &id,
        json!({ "plan_hash": hash, "copy_values": true }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "the control: {applied}");
}

/// The flow's end, announced twice, turns the import `failed` once; a flow retried after its
/// failure that then succeeds turns it `applied`, once. The imports are listed newest first, a page
/// at a time, and another team's are not found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flows_end_settles_its_import_once() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let _flow = stand_in(&app);
    let (mut alice, ws, item, planned) = planned(&app, "imp-end").await;
    let (id, hash) = id_and_hash(&planned);
    let body = json!({ "plan_hash": hash, "values": { "DATABASE_URL": "v" } });
    let (status, applied) = apply(&mut alice, &id, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    let flow_id = applied["flow"].as_str().unwrap().to_owned();
    let consumer = app.consumer("accounts.imports");
    let ended = |kind: &str| {
        ever_one_core::Event::new(
            ulid::Ulid::new(),
            0,
            format!("deploy-flow:{ws}"),
            kind,
            time::OffsetDateTime::now_utc(),
            json!({ "id": flow_id, "status": kind.trim_start_matches("deploy-flow."),
                    "at": "2026-11-22T00:00:00Z" }),
        )
    };
    // Another team's flow of that id changes nothing.
    let elsewhere = ever_one_core::Event::new(
        ulid::Ulid::new(),
        0,
        format!("deploy-flow:{}", WorkspaceId::new()),
        "deploy-flow.failed",
        time::OffsetDateTime::now_utc(),
        json!({ "id": flow_id, "status": "failed" }),
    );
    consumer.handle(&elsewhere).await.unwrap();
    assert_eq!(import(&mut alice, &id).await["state"], "applying");
    for _ in 0..2 {
        consumer.handle(&ended("deploy-flow.failed")).await.unwrap();
    }
    let got = import(&mut alice, &id).await;
    assert_eq!(got["state"], "failed");
    assert!(got["finished_at"].is_string(), "{got}");
    assert_eq!(
        events_of(&app, ws, &id, "accounts.import_failed")
            .await
            .len(),
        1
    );
    for _ in 0..2 {
        consumer
            .handle(&ended("deploy-flow.succeeded"))
            .await
            .unwrap();
    }
    assert_eq!(import(&mut alice, &id).await["state"], "applied");
    assert_eq!(
        events_of(&app, ws, &id, "accounts.import_applied")
            .await
            .len(),
        1
    );

    // Newest first, a page at a time.
    let (status, newer) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{newer}");
    let newer = newer["import"].as_str().unwrap().to_owned();
    let (status, page) = alice
        .call(Method::GET, "/v1/accounts/imports?limit=1", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["imports"][0]["id"], newer.as_str());
    assert!(
        page["imports"][0].get("plan").is_none(),
        "a list shows no plan"
    );
    let next = page["next"].as_str().unwrap().to_owned();
    let (_, rest) = alice
        .call(
            Method::GET,
            &format!("/v1/accounts/imports?limit=1&cursor={next}"),
            None,
        )
        .await;
    assert_eq!(rest["imports"][0]["id"], id.as_str());
    let (_, applied_only) = alice
        .call(Method::GET, "/v1/accounts/imports?state=applied", None)
        .await;
    assert_eq!(applied_only["imports"].as_array().unwrap().len(), 1);
    // Another team: not found, listed nowhere, not applied.
    let (mut bob, _) = owner(&app, "imp-end-other").await;
    let (status, _) = bob
        .call(Method::GET, &format!("/v1/accounts/imports/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, listed) = bob.call(Method::GET, "/v1/accounts/imports", None).await;
    assert!(listed["imports"].as_array().unwrap().is_empty(), "{listed}");
    let (status, _) = apply(&mut bob, &newer, json!({ "plan_hash": hash }), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Scenario 4: the `small` project's file plans as the project in the account does; a name no
/// importer reads, or a file over 1 MiB, is refused; the file's content is in no table (its digest
/// is), and its import is applied with the file given again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_file_plans_as_the_same_project_in_an_account() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let (mut alice, _, _, from_item) = planned(&app, "imp-file").await;
    let small: Value = serde_json::from_str(&std::fs::read_to_string(SMALL).unwrap()).unwrap();
    let mut project = small["details"]["app.project:prj-1"].clone();
    let marker = format!("file-content-{}", ulid::Ulid::new());
    project["notes"] = json!(marker);
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&project).unwrap());
    let file = json!({ "name": "fake-platform.json", "content_base64": encoded });
    let (status, from_file) = plan(&mut alice, json!({ "file": file })).await;
    assert_eq!(status, StatusCode::CREATED, "{from_file}");
    assert_eq!(from_file["flow_input"], from_item["flow_input"]);
    assert_eq!(from_file["unmapped"], from_item["unmapped"]);
    assert_eq!(codes(&from_file["findings"]), codes(&from_item["findings"]));
    assert_eq!(from_file["source"]["kind"], "project_file");
    assert_eq!(from_file["values_copyable"], false);
    let digest = from_file["source"]["file_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(digest.len(), 64);
    assert_eq!(tables_holding(&app, &marker).await, [] as [String; 0]);
    assert!(
        tables_holding(&app, &digest)
            .await
            .contains(&"p_accounts.imports".to_owned()),
        "control: the digest is kept"
    );
    // A name no importer reads; a file over 1 MiB.
    let other = json!({ "file": { "name": "other.json", "content_base64": encoded } });
    let (status, refused) = plan(&mut alice, other).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["reason"], "no_importer");
    let large = base64::engine::general_purpose::STANDARD.encode(vec![b' '; 1024 * 1024 + 1]);
    let big = json!({ "file": { "name": "fake-platform.json", "content_base64": large } });
    let (status, _) = plan(&mut alice, big).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Applied with the file given again.
    let (id, hash) = id_and_hash(&from_file);
    let values = json!({ "DATABASE_URL": "v" });
    let (status, refused) = apply(
        &mut alice,
        &id,
        json!({ "plan_hash": hash, "values": values }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, applied) = apply(
        &mut alice,
        &id,
        json!({ "plan_hash": hash, "values": values, "file": file }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    assert_eq!(
        flow.creates.lock().unwrap()[0]["repository"],
        from_item["flow_input"]["repository"]
    );
}

/// A planned import not applied within 7 days is `discarded` by the daily prune, with its event
/// and an audit row; a newer one stays `planned` (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_planned_import_is_discarded_after_seven_days() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let _flow = stand_in(&app);
    let (mut alice, ws, item, planned) = planned(&app, "imp-prune").await;
    let (old, _) = id_and_hash(&planned);
    let (status, newer) = plan(&mut alice, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{newer}");
    let newer = newer["import"].as_str().unwrap().to_owned();
    sqlx::query(
        "UPDATE p_accounts.imports SET created_at = now() - interval '8 days' WHERE id = $1",
    )
    .bind(&old)
    .execute(app.inspect())
    .await
    .unwrap();
    let handler = app.jobs.handler("accounts.prune").unwrap();
    assert!(matches!(
        handler.run(json!({})).await,
        ever_one_plugin_api::JobOutcome::Done
    ));
    assert_eq!(import(&mut alice, &old).await["state"], "discarded");
    assert_eq!(import(&mut alice, &newer).await["state"], "planned");
    let events = events_of(&app, ws, &old, "accounts.import_discarded").await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["state"], "discarded");
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'accounts.imports.discarded' AND target = $1",
    )
    .bind(&old)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audits, 1);
    assert_eq!(
        events_of(&app, ws, &newer, "accounts.import_discarded").await,
        [] as [serde_json::Value; 0]
    );
}

/// The `sentinel` account's project value: copied from the account, it may reach the deploy
/// flow's sealed store only.
#[cfg(all(
    feature = "plugin-sources",
    feature = "plugin-vcs-fake",
    feature = "plugin-deploy-flow",
    feature = "plugin-compute",
    feature = "plugin-resources"
))]
const SENTINEL_VALUE: &str = "SENTINEL-H60-VALUE-7f3a";

/// Drives a deploy flow's program, and the programs of the resource it makes, until it ends.
#[cfg(all(
    feature = "plugin-sources",
    feature = "plugin-vcs-fake",
    feature = "plugin-deploy-flow",
    feature = "plugin-compute",
    feature = "plugin-resources"
))]
async fn finish_flow(app: &App, client: &mut Client, flow: &str) -> Value {
    let engine = app.jobs.programs.clone().expect("the program engine");
    for _ in 0..crate::e2e::looks(250) {
        let (status, got) = client
            .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{got}");
        if matches!(
            got["status"].as_str(),
            Some("succeeded" | "failed" | "canceled")
        ) {
            return got;
        }
        if let Some(program) = got["program"].as_str() {
            let _ = engine
                .run_program(&ever_one_programs::ProgramId::parse(program).unwrap())
                .await;
        }
        let resource = got["steps"].as_array().and_then(|s| {
            s.iter()
                .find(|s| s["op"] == "create_resource")
                .and_then(|s| s["object"].as_str().map(str::to_owned))
        });
        if let Some(resource) = resource {
            let (_, programs) = client
                .call(
                    Method::GET,
                    &format!("/v1/programs?subject={resource}&status=active"),
                    None,
                )
                .await;
            for p in programs.as_array().cloned().unwrap_or_default() {
                if let Some(id) = p["id"].as_str() {
                    let _ = engine
                        .run_program(&ever_one_programs::ProgramId::parse(id).unwrap())
                        .await;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    panic!("flow {flow} never ended");
}

/// A-H60-5, the value's half: the `sentinel` account's project, on the fake Git host, imported with
/// `copy_values` through the real deploy flow: the copied value is set on the app (by name:
/// control), and is in no table, event, audit row or program state, and in no captured log line
/// (control: the variable's name is found, in the import and in the app's variables).
#[cfg(all(
    feature = "plugin-sources",
    feature = "plugin-vcs-fake",
    feature = "plugin-deploy-flow",
    feature = "plugin-compute",
    feature = "plugin-resources"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copied_value_reaches_the_deploy_flow_and_nothing_else() {
    let captured = {
        let _serial = super::SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::logs::install()
    };
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    super::logs::watch(SENTINEL_VALUE);
    let (mut alice, ws) = owner(&app, "imp-sentinel").await;
    // The project's repository, on the fake Git host (once per process).
    let (status, repo) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/repos",
            Some(json!({
                "name": "h60-import-sentinel",
                "visibility": "public",
                "files": {
                    "package.json": r#"{"name":"sentinel-app","scripts":{"start":"node index.js"}}"#,
                    "index.js": "require('http').createServer().listen(3000)"
                }
            })),
        )
        .await;
    assert!(
        matches!(status, StatusCode::CREATED | StatusCode::CONFLICT),
        "{repo}"
    );
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "imp-sentinel" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let connection = connect_ok(&mut alice, "sentinel").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let item = item_id(&mut alice, &connection, "app.project:prj-s").await;
    let project = format!(
        "imp-s-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let (status, planned) = plan(
        &mut alice,
        json!({ "item": item, "overrides": { "target": target, "project": project } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{planned}");
    assert_eq!(planned["deploy_plan"]["blocked"], false, "{planned}");
    let (id, hash) = id_and_hash(&planned);
    let (status, applied) = apply(
        &mut alice,
        &id,
        json!({ "plan_hash": hash, "copy_values": true }),
        Some("imp-sentinel-1"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    assert!(!applied.to_string().contains(SENTINEL_VALUE));
    let flow = applied["flow"].as_str().unwrap().to_owned();
    let ended = finish_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    app.drain_consumers().await;
    assert_eq!(import(&mut alice, &id).await["state"], "applied");
    let resource = ended["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["op"] == "create_resource")
        .and_then(|s| s["object"].as_str())
        .unwrap()
        .to_owned();
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM p_secrets.variables WHERE workspace_id = $1 AND resource_id = $2",
    )
    .bind(ws.to_string())
    .bind(&resource)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        names,
        ["API_SECRET"],
        "control: the copied value was set, by name"
    );
    // The sweep: every plugin and core table, the outbox and the audit log among them.
    assert_eq!(
        tables_holding(&app, SENTINEL_VALUE).await,
        Vec::<String>::new()
    );
    let holding = tables_holding(&app, "API_SECRET").await;
    assert!(
        holding.contains(&"p_accounts.imports".to_owned())
            && holding.contains(&"p_secrets.variables".to_owned()),
        "control: the name is found: {holding:?}"
    );
    if captured {
        assert_eq!(
            super::logs::seen(SENTINEL_VALUE),
            0,
            "a log line held the value"
        );
    }
}

/// The `sentinel` account's project, on the fake Git host, planned onto a fake target of the
/// client's team under a project name of its own: the import, its `plan_hash`, and the plan's
/// request (to plan it again).
#[cfg(all(
    feature = "plugin-sources",
    feature = "plugin-vcs-fake",
    feature = "plugin-deploy-flow",
    feature = "plugin-compute",
    feature = "plugin-resources"
))]
async fn sentinel_planned(client: &mut Client, tag: &str) -> (String, String, Value) {
    let (status, repo) = client
        .call(
            Method::POST,
            "/v1/vcs-fake/repos",
            Some(json!({
                "name": "h60-import-sentinel",
                "visibility": "public",
                "files": {
                    "package.json": r#"{"name":"sentinel-app","scripts":{"start":"node index.js"}}"#,
                    "index.js": "require('http').createServer().listen(3000)"
                }
            })),
        )
        .await;
    assert!(
        matches!(status, StatusCode::CREATED | StatusCode::CONFLICT),
        "{repo}"
    );
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": tag })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let connection = connect_ok(client, "sentinel").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let item = item_id(client, &connection, "app.project:prj-s").await;
    let project = format!(
        "{tag}-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let request = json!({ "item": item,
                          "overrides": { "target": target["id"], "project": project } });
    let (status, planned) = plan(client, request.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{planned}");
    assert_eq!(planned["deploy_plan"]["blocked"], false, "{planned}");
    let (id, hash) = id_and_hash(&planned);
    (id, hash, request)
}

/// Through the real deploy flow: the create committed and its flow made the project, but the flow
/// was never recorded (the row put back as that stop leaves it). A plan made now differs (control),
/// yet the same key and body answer `202` with that flow, which the import then follows to
/// `applied`. The real deploy flow lists the flow the import's key made, so the resend reads no
/// source.
#[cfg(all(
    feature = "plugin-sources",
    feature = "plugin-vcs-fake",
    feature = "plugin-deploy-flow",
    feature = "plugin-compute",
    feature = "plugin-resources"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_committed_create_whose_flow_was_never_recorded_is_answered_again() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "imp-s1").await;
    let (id, hash, request) = sentinel_planned(&mut alice, "imp-s1").await;
    let body = json!({ "plan_hash": hash, "copy_values": true });
    let (status, applied) = apply(&mut alice, &id, body.clone(), Some("imp-s1-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    let made = applied["flow"].as_str().unwrap().to_owned();
    let ended = finish_flow(&app, &mut alice, &made).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    stopped_before_recording(&app, &id).await;
    let (status, again) = plan(&mut alice, request).await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    assert_ne!(
        again["plan_hash"],
        hash.as_str(),
        "control: the plan differs now"
    );

    shared().reset(ws);
    let (status, resumed) = apply(&mut alice, &id, body, Some("imp-s1-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["flow"], made.as_str());
    assert!(shared().calls(ws).is_empty(), "the source was not read");
    app.drain_consumers().await;
    assert_eq!(
        state_and_flow(&mut alice, &id).await,
        (json!("applied"), json!(made))
    );
}
