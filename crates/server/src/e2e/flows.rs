//! Operations workflows on the assembled app (spec 082 / H61) with the stand-in kinds and real
//! Postgres: a version only when the document changed, the saver's permissions (A-H61-6, save
//! half), export and import, a kind whose plugin is off (`needs_plugin`), kinds and templates, and
//! tenancy: another workspace's `wfl_`, `wfr_` and `wfh_` are not found on any route or action;
//! scenario 1 run by hand through REST to its end, on the stand-ins and the core kinds; and a
//! committed event starts the runs its triggers match, through the durable consumer; a signed call
//! to a webhook trigger's address starts its workflow.

use axum::http::{Method, StatusCode};
use ever_one_core::{Principal, WorkspaceId};
use serde_json::{Value, json};

use super::{App, Client, app_with, join, switch_to, unique};

const URL: &str = "http://localhost:8970";

fn fake_on() -> Value {
    json!({ "flow-steps-fake": { "enabled": true } })
}

/// A signed-in owner of a fresh team, and the team's id.
async fn owner(app: &App, email: &str) -> (Client, WorkspaceId) {
    let mut client = app.sign_in(email).await;
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Flows {}", ulid::Ulid::new()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    switch_to(&mut client, ws).await;
    (client, ws)
}

/// The workflow of scenario 1 on the stand-in kinds: back up, deploy, roll back on failure; a fake
/// event and a webhook start it.
fn document(name: &str) -> Value {
    json!({
        "schema": "ever-flow/v1",
        "name": name,
        "inputs": { "app": { "type": "resource", "required": true } },
        "triggers": [
            { "kind": "fake.event", "filter": { "name": "pushed" }, "debounce": "30s" },
            { "kind": "webhook", "filter": { "fields": ["ref"] } }
        ],
        "steps": {
            "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" }, "with": { "scope": "databases" } },
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" }, "with": { "commit": "abc1234" } },
            "undo": { "kind": "rollback", "on": { "resource": "{{inputs.app}}" }, "with": { "data": true } }
        },
        "edges": [
            { "from": "backup", "to": "deploy", "when": "success" },
            { "from": "deploy", "to": "undo", "when": "failure" }
        ]
    })
}

async fn create(client: &mut Client, document: &Value) -> Value {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/flows",
            Some(json!({ "document": document })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// The owner of `workspace`, as the global lookup sees a caller.
async fn principal_of(pool: &sqlx::PgPool, workspace: WorkspaceId) -> Principal {
    let account: String = sqlx::query_scalar(
        "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner' LIMIT 1",
    )
    .bind(workspace.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    Principal::Assistant {
        on_behalf_of: account.parse().unwrap(),
        team_sso: false,
    }
}

fn resolvers(app: &App) -> ever_one_resources_api::ObjectResolvers {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("flows"))
        .get::<ever_one_resources_api::ObjectResolvers>()
        .unwrap()
}

/// A save makes a version only when the canonical document changed; the trigger rows are rebuilt; a
/// webhook trigger's secret is shown once and stored sealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_save_makes_a_version_only_when_the_document_changes() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, &unique("flows-versions")).await;
    let first = create(&mut alice, &document("Deploy safely")).await;
    assert_eq!(first["version"], 1);
    assert_eq!(first["changed"], true);
    assert_eq!(first["workflow"]["needs_plugin"], false, "{first}");
    let id = first["workflow"]["id"].as_str().unwrap().to_owned();
    let hooks = first["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 1, "{first}");
    let hook = hooks[0]["id"].as_str().unwrap().to_owned();
    // No answer of an action carries the secret (the assistant and MCP clients keep answers); the
    // REST route reveals it once.
    assert!(!first.to_string().contains("wfs_"), "{first}");
    assert_eq!(
        hooks[0]["reveal"],
        json!(format!("/v1/flows/{id}/hooks/{hook}/secret"))
    );
    let (status, through_action) = alice
        .call(
            Method::POST,
            "/v1/actions/flows.save",
            Some(json!({ "input": { "document": document("Through the action layer") } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{through_action}");
    assert_eq!(through_action["hooks"].as_array().map(Vec::len), Some(1));
    assert!(
        !through_action.to_string().contains("wfs_"),
        "{through_action}"
    );
    let reveal = format!("/v1/flows/{id}/hooks/{hook}/secret");
    let (status, shown) = alice.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let secret = shown["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("wfs_"));
    let (status, again) = alice.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert_eq!(again["reason"], "secret_revealed");
    // The version keeps what a run is held to: the saver's permissions and sign-in.
    let (granted, team_sso): (Vec<String>, bool) = sqlx::query_as(
        "SELECT granted, team_sso FROM p_flows.versions WHERE workflow_id = $1 AND version = 1",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    // Only what its steps need (the stand-ins' permission), not everything the saver holds
    // (`flows:write`, `teams:read`, ...).
    assert_eq!(granted, ["flow-steps-fake:run"], "{granted:?}");
    assert!(!team_sso);
    let sealed: String =
        sqlx::query_scalar("SELECT secret_sealed FROM p_flows.hooks WHERE id = $1")
            .bind(&hook)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(
        !sealed.contains(&secret[4..]),
        "the secret is stored sealed"
    );

    // The same document, written as YAML with its keys in another order: no new version, and no
    // secret shown again.
    let yaml = "name: Deploy safely\nschema: ever-flow/v1\nedges:\n  - { when: failure, to: undo, from: deploy }\n  - { when: success, to: deploy, from: backup }\nsteps:\n  undo: { with: { data: true }, on: { resource: \"{{inputs.app}}\" }, kind: rollback }\n  deploy: { with: { commit: abc1234 }, on: { resource: \"{{inputs.app}}\" }, kind: deploy }\n  backup: { with: { scope: databases }, on: { resource: \"{{inputs.app}}\" }, kind: backup }\ntriggers:\n  - { kind: fake.event, filter: { name: pushed }, debounce: 30s }\n  - { kind: webhook, filter: { fields: [ref] } }\ninputs:\n  app: { required: true, type: resource }\n";
    let (status, same) = alice
        .call(
            Method::PUT,
            &format!("/v1/flows/{id}"),
            Some(json!({ "text": yaml })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["version"], 1);
    assert_eq!(same["changed"], false);
    assert_eq!(same["hooks"], json!([]));

    // A changed document makes version 2; the webhook trigger keeps its hook.
    let (status, second) = alice
        .call(
            Method::PUT,
            &format!("/v1/flows/{id}"),
            Some(json!({ "document": document("Deploy safely, renamed") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["version"], 2);
    assert_eq!(second["hooks"], json!([]), "the hook is kept");
    assert_ne!(second["workflow"]["hash"], first["workflow"]["hash"]);

    let (_, versions) = alice
        .call(Method::GET, &format!("/v1/flows/{id}/versions"), None)
        .await;
    let listed: Vec<i64> = versions["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["version"].as_i64().unwrap())
        .collect();
    assert_eq!(listed, [2, 1]);
    let (status, v1) = alice
        .call(Method::GET, &format!("/v1/flows/{id}/versions/1"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{v1}");
    assert_eq!(v1["hash"], first["workflow"]["hash"]);
    assert_eq!(v1["document"]["name"], "Deploy safely");

    let (status, got) = alice
        .call(Method::GET, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["version"], 2);
    assert_eq!(got["trigger_rows"][1]["hook"], json!(hook));
    assert_eq!(got["trigger_rows"][0]["event_types"], json!(["fake.event"]));
    assert_eq!(got["trigger_rows"][0]["debounce_ms"], 30_000);
    let (_, list) = alice.call(Method::GET, "/v1/flows", None).await;
    assert!(
        list["workflows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["id"] == json!(id))
    );

    // Two versions announced on the workspace's topic, and audited.
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE topic = $1 AND event_type = 'flows.saved' AND data->>'id' = $2",
    )
    .bind(format!("flows:{ws}"))
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(events, 2);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE target = $1 AND action IN ('flows.create', 'flows.save')",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 2);

    // Pause and resume; a paused workflow says so.
    let (status, paused) = alice
        .call(
            Method::POST,
            &format!("/v1/flows/{id}/pause"),
            Some(json!({ "reason": "maintenance" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(
        (paused["state"].as_str(), paused["paused_reason"].as_str()),
        (Some("paused"), Some("maintenance"))
    );
    let (_, resumed) = alice
        .call(Method::POST, &format!("/v1/flows/{id}/resume"), None)
        .await;
    assert_eq!(resumed["state"], "active");

    // Delete is soft: the workflow is gone from every route, its versions stay, its hook goes.
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_flows.versions WHERE workflow_id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(kept, 2);
    let hooks_left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_flows.hooks WHERE workflow_id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(hooks_left, 0);
}

/// A hook's secret is shown only to whoever saved the trigger that made it; another member who may
/// write workflows is refused and does not use it up (control: the saver is shown it after that).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_secret_is_shown_only_to_the_saver_of_its_trigger() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, &unique("flows-hook-saver")).await;
    let mut member = join(&app, &mut alice, &unique("flows-hook-member"), "member").await;
    switch_to(&mut member, ws).await;
    let saved = create(&mut alice, &document("Hooked")).await;
    let id = saved["workflow"]["id"].as_str().unwrap().to_owned();
    let hook = saved["hooks"][0]["id"].as_str().unwrap().to_owned();
    let reveal = format!("/v1/flows/{id}/hooks/{hook}/secret");
    let (status, answer) = member.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert!(!answer.to_string().contains("wfs_"), "{answer}");
    let (status, shown) = alice.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert!(
        shown["secret"]
            .as_str()
            .is_some_and(|s| s.starts_with("wfs_")),
        "{shown}"
    );
}

/// A hook made before its creator was kept (`created_by` empty) is shown to whoever saved the
/// version that made it, never to an admin who took the workflow over with a later version
/// (control: the one who saved it is shown it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_hooks_secret_is_not_shown_to_whoever_took_the_workflow_over() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, &unique("flows-hook-older")).await;
    let mut admin = join(&app, &mut alice, &unique("flows-hook-admin"), "admin").await;
    switch_to(&mut admin, ws).await;
    let saved = create(&mut alice, &document("Hooked earlier")).await;
    let id = saved["workflow"]["id"].as_str().unwrap().to_owned();
    let hook = saved["hooks"][0]["id"].as_str().unwrap().to_owned();
    // As a hook made before the column: no creator kept.
    sqlx::query("UPDATE p_flows.hooks SET created_by = NULL WHERE id = $1")
        .bind(&hook)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, taken) = admin
        .call(
            Method::PUT,
            &format!("/v1/flows/{id}"),
            Some(json!({ "document": document("Hooked earlier, taken over") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    assert_eq!(taken["version"], 2, "{taken}");
    let reveal = format!("/v1/flows/{id}/hooks/{hook}/secret");
    let (status, answer) = admin.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert!(!answer.to_string().contains("wfs_"), "{answer}");
    let (status, shown) = alice.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert!(
        shown["secret"]
            .as_str()
            .is_some_and(|s| s.starts_with("wfs_")),
        "{shown}"
    );
}

/// A-H61-6, save half: a member (who holds `flows:write`) lacks the stand-in kinds' permission and
/// cannot save a workflow with those steps; the owner can (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_cannot_save_a_step_they_could_not_run() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, &unique("flows-owner")).await;
    let member_email = unique("flows-member");
    let mut member = join(&app, &mut alice, &member_email, "member").await;
    switch_to(&mut member, ws).await;

    let (status, refused) = member
        .call(
            Method::POST,
            "/v1/flows",
            Some(json!({ "document": document("Member's") })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["reason"], "document_invalid");
    let problems = refused["problems"].as_array().unwrap();
    for step in ["backup", "deploy", "undo"] {
        assert!(
            problems
                .iter()
                .any(|p| p["code"] == "permission.missing" && p["path"] == format!("/steps/{step}")),
            "{step}: {refused}"
        );
    }
    let (_, checked) = member
        .call(
            Method::POST,
            "/v1/flows/validate",
            Some(json!({ "document": document("Member's") })),
        )
        .await;
    assert_eq!(checked["valid"], false, "{checked}");
    let nothing: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_flows.workflows WHERE workspace_id = $1")
            .bind(ws.to_string())
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(nothing, 0, "a refused save stores nothing");

    // Control: the owner holds the permission and saves the same document.
    let saved = create(&mut alice, &document("Owner's")).await;
    let id = saved["workflow"]["id"].as_str().unwrap();
    // The member reads it, and cannot save a version of it either.
    let (status, _) = member
        .call(Method::GET, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = member
        .call(
            Method::PUT,
            &format!("/v1/flows/{id}"),
            Some(json!({ "document": document("Taken over") })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Resuming runs it again with its saver's rights, so the member, who lacks its steps'
    // permission, cannot resume it (control: the owner can).
    let (status, _) = alice
        .call(Method::POST, &format!("/v1/flows/{id}/pause"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = member
        .call(Method::POST, &format!("/v1/flows/{id}/resume"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("flow-steps-fake:run"),
        "{body}"
    );
    let (_, still) = member
        .call(Method::GET, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(still["state"], "paused");
    let (status, resumed) = alice
        .call(Method::POST, &format!("/v1/flows/{id}/resume"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["state"], "active");
    // Pausing takes nothing beyond writing workflows.
    let (status, _) = member
        .call(Method::POST, &format!("/v1/flows/{id}/pause"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
}

/// Export then import gives the same hash, as JSON and as YAML.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_then_import_gives_the_same_hash() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-export")).await;
    let saved = create(&mut alice, &document("Exported")).await;
    let (id, hash) = (
        saved["workflow"]["id"].as_str().unwrap().to_owned(),
        saved["workflow"]["hash"].as_str().unwrap().to_owned(),
    );
    for format in ["json", "yaml"] {
        let (status, exported) = alice
            .call(
                Method::GET,
                &format!("/v1/flows/{id}/export?format={format}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{exported}");
        assert_eq!(exported["hash"], json!(hash));
        let (status, imported) = alice
            .call(
                Method::POST,
                "/v1/flows/import",
                Some(json!({ "text": exported["text"] })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{imported}");
        assert_ne!(imported["workflow"]["id"], json!(id), "a new workflow");
        assert_eq!(imported["workflow"]["hash"], json!(hash), "{format}");
    }
    // Control: an edited export imports with another hash.
    let (_, exported) = alice
        .call(Method::GET, &format!("/v1/flows/{id}/export"), None)
        .await;
    let edited = exported["text"]
        .as_str()
        .unwrap()
        .replace("abc1234", "def5678");
    let (_, imported) = alice
        .call(
            Method::POST,
            "/v1/flows/import",
            Some(json!({ "text": edited })),
        )
        .await;
    assert_ne!(imported["workflow"]["hash"], json!(hash));
}

/// A stored workflow whose kinds' plugin is off reads `needs_plugin` and names the plugins
/// (control: with the plugin on, it does not); a new save with those kinds is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_workflow_whose_kind_is_gone_reads_needs_plugin() {
    let Some(with_fake) = app_with(URL, fake_on()).await else {
        return;
    };
    let email = unique("flows-needs");
    let (mut alice, ws) = owner(&with_fake, &email).await;
    let saved = create(&mut alice, &document("Needs the fake")).await;
    let id = saved["workflow"]["id"].as_str().unwrap().to_owned();
    // Control: with the stand-in kinds on, it reads as runnable.
    assert_eq!(saved["workflow"]["needs_plugin"], false);
    let (_, read) = alice
        .call(Method::GET, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(read["needs_plugin"], false);
    // One app at a time: the first one gives its test slot back.
    drop(alice);
    drop(with_fake);

    // The same installation with the stand-in kinds switched off.
    let Some(without) = app_with(URL, json!({ "flow-steps-fake": { "enabled": false } })).await
    else {
        return;
    };
    let mut alice_there = without.sign_in(&email).await;
    switch_to(&mut alice_there, ws).await;
    let (status, got) = alice_there
        .call(Method::GET, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["needs_plugin"], true, "{got}");
    let needs = got["needs"].as_array().unwrap();
    let plugin_of = |kind: &str| {
        needs
            .iter()
            .find(|n| n["kind"] == kind)
            .map(|n| n["plugin"].clone())
    };
    assert_eq!(plugin_of("backup"), Some(json!("backups")));
    assert_eq!(plugin_of("deploy"), Some(json!("deployments")));
    assert_eq!(plugin_of("fake.event"), Some(json!("flow-steps-fake")));
    assert_eq!(plugin_of("webhook"), None, "flows' own kind is there");
    let (_, list) = alice_there.call(Method::GET, "/v1/flows", None).await;
    let listed = list["workflows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == json!(id))
        .unwrap();
    assert_eq!(listed["needs_plugin"], true);
    let (status, refused) = alice_there
        .call(
            Method::POST,
            "/v1/flows",
            Some(json!({ "document": document("Again") })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert!(
        refused["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["code"] == "kind.unknown"
                && p["message"]
                    .as_str()
                    .unwrap()
                    .contains("needs plugin backups")),
        "{refused}"
    );
}

/// Every registered kind is listed with its schema; a template needing a missing kind says which
/// plugin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kinds_and_templates_say_what_is_installed() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-kinds")).await;
    let (status, kinds) = alice.call(Method::GET, "/v1/flows/kinds", None).await;
    assert_eq!(status, StatusCode::OK, "{kinds}");
    let steps = kinds["steps"].as_array().unwrap();
    for id in [
        "deploy",
        "rollback",
        "backup",
        "restore",
        "restart",
        "run_command",
    ] {
        let kind = steps
            .iter()
            .find(|k| k["id"] == id)
            .unwrap_or_else(|| panic!("{id}"));
        assert_eq!(kind["owner"], "flow-steps-fake");
        assert_eq!(kind["fallback"], true);
        assert_eq!(kind["inputs"]["type"], "object", "{id} lists its schema");
    }
    let triggers = kinds["triggers"].as_array().unwrap();
    // `push` and `tag` come from `sources`.
    for id in ["manual", "webhook", "fake.event", "push", "tag"] {
        assert!(triggers.iter().any(|k| k["id"] == id), "{id}");
    }

    let templates = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("flows"))
        .get::<ever_one_flow_api::FlowTemplates>()
        .unwrap();
    let usable = ever_one_flow_api::Template {
        id: "restart_on_request",
        owner: "flow-steps-fake",
        title: "Restart on request",
        audience: &["operators"],
        description: "Restart a resource by hand.",
        document: r#"{"schema":"ever-flow/v1","name":"Restart","inputs":{"app":{"type":"resource"}},
            "triggers":[{"kind":"manual"}],
            "steps":{"restart":{"kind":"restart","on":{"resource":"{{inputs.app}}"}}}}"#,
    };
    let needs_operator = ever_one_flow_api::Template {
        id: "ask_when_down",
        title: "Ask the operator",
        document: r#"{"schema":"ever-flow/v1","name":"Ask","triggers":[{"kind":"manual"}],
            "steps":{"ask":{"kind":"ask_operator"}}}"#,
        ..usable
    };
    assert!(templates.register(usable));
    assert!(templates.register(needs_operator));
    let (_, listed) = alice
        .call(Method::GET, "/v1/flows/templates?audience=operators", None)
        .await;
    let find = |id: &str| {
        listed["templates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id}: {listed}"))
    };
    assert_eq!(find("restart_on_request")["usable"], true);
    let blocked = find("ask_when_down");
    assert_eq!(blocked["usable"], false);
    assert_eq!(blocked["needs"][0]["kind"], "ask_operator");
    assert_eq!(blocked["needs"][0]["plugin"], "operator");
    let (_, none) = alice
        .call(Method::GET, "/v1/flows/templates?audience=developers", None)
        .await;
    assert!(
        none["templates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["id"] != "ask_when_down"),
        "the audience filter"
    );
}

/// Another workspace's workflow, run and hook are not found on any route, any action and in the
/// global lookup; the owner's workspace answers (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_workspaces_workflow_run_and_hook_are_not_found() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, &unique("flows-tenant-a")).await;
    let (mut bob, bob_ws) = owner(&app, &unique("flows-tenant-b")).await;
    let saved = create(&mut alice, &document("Alice's")).await;
    let id = saved["workflow"]["id"].as_str().unwrap().to_owned();
    let hook = saved["hooks"][0]["id"].as_str().unwrap().to_owned();
    let run = ever_one_resources_api::ids::new_id("wfr");
    sqlx::query(
        "INSERT INTO p_flows.runs (id, workspace_id, workflow_id, version, status)
         VALUES ($1, $2, $3, 1, 'succeeded')",
    )
    .bind(&run)
    .bind(ws.to_string())
    .bind(&id)
    .execute(app.inspect())
    .await
    .unwrap();

    let routes = |id: &str| -> Vec<(Method, String, Option<Value>)> {
        vec![
            (Method::GET, format!("/v1/flows/{id}"), None),
            (Method::GET, format!("/v1/flows/{id}/versions"), None),
            (Method::GET, format!("/v1/flows/{id}/versions/1"), None),
            (
                Method::GET,
                format!("/v1/flows/{id}/export?format=yaml"),
                None,
            ),
            (Method::POST, format!("/v1/flows/{id}/pause"), None),
            (Method::POST, format!("/v1/flows/{id}/resume"), None),
            (
                Method::PUT,
                format!("/v1/flows/{id}"),
                Some(json!({ "document": document("Taken over") })),
            ),
        ]
    };
    // Controls first: alice reaches every route of hers.
    for (method, path, body) in routes(&id) {
        let (status, answer) = alice.call(method.clone(), &path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
    }
    let lookups = resolvers(&app);
    let alice_principal = principal_of(app.inspect(), ws).await;
    for (object, kind) in [
        (&id, "workflow"),
        (&run, "workflow_run"),
        (&hook, "workflow_hook"),
    ] {
        let found = lookups
            .resolve(&alice_principal, ws, object)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{object}"));
        assert_eq!(found.kind, kind);
    }

    // The run's routes: alice reads hers and cancelling a finished run leaves it as it is.
    let run_routes = |run: &str| -> Vec<(Method, String, Option<Value>)> {
        vec![
            (Method::GET, format!("/v1/flows/runs/{run}"), None),
            (Method::GET, format!("/v1/flows/runs/{run}/logs"), None),
            (Method::POST, format!("/v1/flows/runs/{run}/cancel"), None),
        ]
    };
    for (method, path, body) in run_routes(&run) {
        let (status, answer) = alice.call(method.clone(), &path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
    }
    let (_, runs) = alice.call(Method::GET, "/v1/flows/runs", None).await;
    assert!(
        runs["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == json!(run)),
        "{runs}"
    );

    // Bob cannot reveal alice's hook secret (and his try does not use it up).
    let reveal = format!("/v1/flows/{id}/hooks/{hook}/secret");
    let (status, answer) = bob.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    let (status, answer) = alice.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    // Nor rotate it.
    let (status, answer) = bob
        .call(
            Method::POST,
            &format!("/v1/flows/{id}/hooks/{hook}/rotate"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");

    // Bob, in his own team, reaches none of it: every route, every action, the lookup.
    let version_before: i32 =
        sqlx::query_scalar("SELECT current_version FROM p_flows.workflows WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    for (method, path, body) in routes(&id) {
        let (status, answer) = bob.call(method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {answer}");
    }
    let (status, answer) = bob
        .call(Method::DELETE, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    let mut bobs_run_routes = run_routes(&run);
    bobs_run_routes.extend([
        (Method::POST, format!("/v1/flows/runs/{run}/replay"), None),
        (
            Method::POST,
            format!("/v1/flows/runs/{run}/approve"),
            Some(json!({ "step": "ok", "decision": "approve" })),
        ),
        (
            Method::POST,
            format!("/v1/flows/{id}/run"),
            Some(json!({ "inputs": { "app": "res_bob" } })),
        ),
    ]);
    for (method, path, body) in bobs_run_routes {
        let (status, answer) = bob.call(method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {answer}");
    }
    let (_, runs) = bob.call(Method::GET, "/v1/flows/runs", None).await;
    assert!(runs["runs"].as_array().unwrap().is_empty(), "{runs}");
    // On a run whose workflow has the approval step, alice gets past the lookup (409: the step is
    // not waiting) where bob gets 404, through the route and the action.
    let approving = create(
        &mut alice,
        &json!({ "schema": "ever-flow/v1", "name": "Approved",
                 "steps": { "ok": { "kind": "approve", "with": { "plan_text": "go" } } } }),
    )
    .await;
    let approving = approving["workflow"]["id"].as_str().unwrap().to_owned();
    let approval_run = ever_one_resources_api::ids::new_id("wfr");
    sqlx::query(
        "INSERT INTO p_flows.runs (id, workspace_id, workflow_id, version, status)
         VALUES ($1, $2, $3, 1, 'succeeded')",
    )
    .bind(&approval_run)
    .bind(ws.to_string())
    .bind(&approving)
    .execute(app.inspect())
    .await
    .unwrap();
    let approve = format!("/v1/flows/runs/{approval_run}/approve");
    let decision = json!({ "step": "ok", "decision": "approve" });
    let action = json!({ "input": { "run": approval_run, "step": "ok", "decision": "approve" } });
    for (who, want) in [
        (&mut alice, StatusCode::CONFLICT),
        (&mut bob, StatusCode::NOT_FOUND),
    ] {
        let (status, answer) = who
            .call(Method::POST, &approve, Some(decision.clone()))
            .await;
        assert_eq!(status, want, "{approve}: {answer}");
        let (status, answer) = who
            .call(
                Method::POST,
                "/v1/actions/flows.runs.approve",
                Some(action.clone()),
            )
            .await;
        assert_eq!(status, want, "flows.runs.approve: {answer}");
    }
    for (action, input) in [
        ("flows.get", json!({ "workflow": id })),
        ("flows.versions.list", json!({ "workflow": id })),
        (
            "flows.versions.get",
            json!({ "workflow": id, "version": 1 }),
        ),
        ("flows.export", json!({ "workflow": id })),
        ("flows.pause", json!({ "workflow": id })),
        ("flows.resume", json!({ "workflow": id })),
        ("flows.delete", json!({ "workflow": id })),
        (
            "flows.save",
            json!({ "workflow": id, "document": document("Taken over") }),
        ),
        (
            "flows.run",
            json!({ "workflow": id, "inputs": { "app": "res_bob" } }),
        ),
        ("flows.runs.get", json!({ "run": run })),
        ("flows.runs.logs", json!({ "run": run })),
        ("flows.cancel", json!({ "run": run })),
        ("flows.replay", json!({ "run": run })),
        (
            "flows.runs.approve",
            json!({ "run": run, "step": "ok", "decision": "approve" }),
        ),
    ] {
        let (status, answer) = bob
            .call(
                Method::POST,
                &format!("/v1/actions/{action}"),
                Some(json!({ "input": input })),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {answer}");
    }
    let (_, list) = bob.call(Method::GET, "/v1/flows", None).await;
    assert!(list["workflows"].as_array().unwrap().is_empty(), "{list}");
    let bob_principal = principal_of(app.inspect(), bob_ws).await;
    for object in [&id, &run, &hook] {
        assert!(
            lookups
                .resolve(&bob_principal, bob_ws, object)
                .await
                .unwrap()
                .is_none(),
            "{object} in bob's workspace"
        );
        assert!(
            lookups
                .resolve(&bob_principal, ws, object)
                .await
                .unwrap()
                .is_none(),
            "{object} asked by a non-member"
        );
    }
    // Nothing of alice's changed.
    let (status, still) = alice
        .call(Method::GET, &format!("/v1/flows/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(still["version"], json!(version_before));
    assert_eq!(still["state"], "active");
}

/// Spec 081: a workflow saved through the assistant leaves no part of its webhook trigger's secret
/// in the conversation. `flows.save` never answers that secret (it is revealed once over REST), so
/// this guards what holds already. Control: the hook's id is kept.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_workflows_hook_secret_never_reaches_the_assistant() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-assistant")).await;
    let call = json!({ "document": document("Saved by the assistant") });
    let convo = super::ask(&app, &mut alice, &format!("call flows.save {call}")).await;
    let answer: String = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages WHERE conversation_id = $1 AND role = 'tool'",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let saved: Value =
        serde_json::from_str(&answer).unwrap_or_else(|_| panic!("not an answer: {answer}"));
    let workflow = saved["workflow"]["id"].as_str().unwrap().to_owned();
    let hook = saved["hooks"][0]["id"].as_str().unwrap().to_owned();
    let (status, shown) = alice
        .call(
            Method::POST,
            &format!("/v1/flows/{workflow}/hooks/{hook}/secret"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let secret = shown["secret"].as_str().unwrap().to_owned();
    assert_eq!(
        super::assistant_rows_holding(&app, &convo, &secret[4..]).await,
        0
    );
    assert!(super::assistant_rows_holding(&app, &convo, &hook).await > 0);
}

/// Runs a workflow by hand (`POST /v1/flows/{id}/run`); answers `(run, program)`.
async fn run_by_hand(client: &mut Client, id: &str) -> (String, String) {
    run_on(client, id, "res_e2eapp").await
}

/// Runs a workflow by hand with its input `app` set to `app`; answers `(run, program)`.
async fn run_on(client: &mut Client, id: &str, app: &str) -> (String, String) {
    let (status, started) = client
        .call(
            Method::POST,
            &format!("/v1/flows/{id}/run"),
            Some(json!({ "inputs": { "app": app } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    (
        started["run"].as_str().unwrap().to_owned(),
        started["program"].as_str().unwrap().to_owned(),
    )
}

/// Drives a run's program until the run ends (a minute at most); answers the run.
async fn drive(app: &App, client: &mut Client, run: &str, program: &str) -> Value {
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    let id = ever_one_programs::ProgramId::parse(program).expect("a program id");
    let deadline = std::time::Instant::now() + super::GIVE_UP;
    while std::time::Instant::now() < deadline {
        engine.run_program(&id).await.expect("run the program");
        let (status, view) = client
            .call(Method::GET, &format!("/v1/flows/runs/{run}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        if matches!(
            view["status"].as_str(),
            Some("succeeded" | "failed" | "canceled" | "refused")
        ) {
            return view;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("run {run} did not end");
}

fn step_status(view: &Value, step: &str) -> String {
    view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["step"] == step)
        .map_or_else(
            || panic!("no step {step}: {view}"),
            |s| s["status"].as_str().unwrap().to_owned(),
        )
}

/// A local service answering 200: the check's stand-in public address (a loopback installation
/// may call itself over `http`).
async fn answering() -> u16 {
    answering_with("ok").await
}

/// A local service answering 200 with `body`.
async fn answering_with(body: &str) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let answer = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    port
}

/// A-H61-2 on the assembled app: scenario 1 run by hand through REST and driven to its end. The
/// check finds nothing listening, so the rollback runs with its data and the saver gets one inbox
/// notification; the run ends failed and handled. Control: with the check answering, the run
/// succeeds and the failure branch is skipped.
#[cfg(all(feature = "plugin-flow-steps-core", feature = "plugin-notifications"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenario_one_runs_to_its_end_and_tells_the_saver() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-run")).await;
    let title = unique("rolled-back");
    let scenario = |url: &str| {
        json!({
            "schema": "ever-flow/v1",
            "name": format!("Deploy safely {}", ulid::Ulid::new()),
            "inputs": { "app": { "type": "resource", "required": true } },
            "steps": {
                "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" }, "with": { "scope": "databases" } },
                "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" }, "with": { "commit": "abc1234" } },
                "check": { "kind": "check", "with": { "http": { "url": url, "expect": "2xx" } } },
                "undo": { "kind": "rollback", "on": { "resource": "{{inputs.app}}" }, "with": { "data": true } },
                "tell": { "kind": "notify", "with": { "to": "saver", "title": title } }
            },
            "edges": [
                { "from": "backup", "to": "deploy", "when": "success" },
                { "from": "deploy", "to": "check", "when": "success" },
                { "from": "check", "to": "undo", "when": "failure" },
                { "from": "undo", "to": "tell", "when": "always" }
            ]
        })
    };

    // Nothing listens on port 1: the check fails.
    let failing = create(&mut alice, &scenario("http://127.0.0.1:1/")).await;
    let id = failing["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_by_hand(&mut alice, &id).await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(view["handled"], true, "{view}");
    assert_eq!(step_status(&view, "check"), "failed");
    assert_eq!(step_status(&view, "undo"), "succeeded");
    assert_eq!(step_status(&view, "tell"), "succeeded");
    let (_, effects) = alice
        .call(Method::GET, "/v1/flow-steps-fake/effects", None)
        .await;
    let rollbacks: Vec<&Value> = effects["effects"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "rollback" && e["key"].as_str().unwrap().starts_with(&run))
        .collect();
    assert_eq!(rollbacks.len(), 1, "{effects}");
    assert_eq!(rollbacks[0]["with"]["data"], true);
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    assert!(
        logs["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["step"] == "check"
                && l["line"].as_str().unwrap().starts_with("the check failed")),
        "{logs}"
    );
    // One inbox notification for the saver.
    let mut told = 0;
    for _ in 0..super::looks(50) {
        app.drain_consumers().await;
        let (status, inbox) = alice.call(Method::GET, "/v1/notifications", None).await;
        assert_eq!(status, StatusCode::OK, "{inbox}");
        told = inbox
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["title"] == json!(title))
            .count();
        if told > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(told, 1, "one notification");

    // Control: the check answers, the run succeeds, the failure branch is skipped.
    let port = answering().await;
    let passing = create(&mut alice, &scenario(&format!("http://127.0.0.1:{port}/"))).await;
    let id = passing["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_by_hand(&mut alice, &id).await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(step_status(&view, "check"), "succeeded");
    assert_eq!(step_status(&view, "undo"), "skipped");
    assert_eq!(step_status(&view, "tell"), "skipped");
}

/// The stand-ins act at `deploy-fake`'s in-memory workload target through the `WorkloadTargets`
/// slot. A-H61-2's success path there: a deploy applies its commit and is done only once the target
/// was seen running it (its start sees the process starting, a poll sees it ready), and a restart
/// replaces the process; a rollback goes back to the definition before. A-H61-4 there: cancelling
/// while a deploy runs, twice, reaches the target once (the workload it started is removed).
/// Control: a finished run's cancel reaches nothing. Under the target's slow profile a process
/// needs six looks to be ready, and the deploy stays running through four polls that see it
/// starting, done at the fifth; a process that crashes in a loop never becomes ready, and fails the
/// deploy once the target calls it degraded.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stand_ins_act_at_the_fake_workload_target() {
    use ever_one_plugin_flow_steps_fake::{target_id, workload_subject};

    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, &unique("flows-target")).await;
    let fake = ever_one_plugin_deploy_fake::workload::shared();
    let target = target_id(ws);
    let serving = |resource: &str| fake.serving(&target, &workload_subject(ws, resource), "app");
    let digest = |commit: &str| Some(ever_one_deploy_api::workload::sha256(commit));
    let counts = || {
        let e = fake.effects(&target);
        (e.applies, e.created, e.replaced, e.destroys)
    };
    let on = json!({ "resource": "{{inputs.app}}" });
    let workflow = |steps: Value, edges: Value| {
        json!({
            "schema": "ever-flow/v1",
            "name": format!("At the target {}", ulid::Ulid::new()),
            "inputs": { "app": { "type": "resource", "required": true } },
            "steps": steps,
            "edges": edges
        })
    };
    let observes = || fake.effects(&target).observes;

    // A deploy, then a restart. Each is done once the target was seen running what it applied,
    // not when the apply answered: it looks before it applies, its start sees the process still
    // starting, and the engine's poll right after sees it ready (`NORMAL_TICKS` is 2).
    let made = create(
        &mut alice,
        &workflow(
            json!({ "deploy": { "kind": "deploy", "on": on, "with": { "commit": "abc1234" } },
                    "restart": { "kind": "restart", "on": on } }),
            json!([{ "from": "deploy", "to": "restart", "when": "success" }]),
        ),
    )
    .await;
    let id = made["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_by_hand(&mut alice, &id).await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(observes(), 6, "applied is not running: three looks a step");
    assert_eq!(serving("res_e2eapp"), digest("abc1234"));
    assert_eq!(counts(), (2, 1, 1, 0), "the restart replaced the process");

    // A rollback goes back to the definition before the latest deploy.
    let made = create(
        &mut alice,
        &workflow(
            json!({ "deploy": { "kind": "deploy", "on": on, "with": { "commit": "def5678" } },
                    "undo": { "kind": "rollback", "on": on } }),
            json!([{ "from": "deploy", "to": "undo", "when": "success" }]),
        ),
    )
    .await;
    let id = made["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_by_hand(&mut alice, &id).await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(serving("res_e2eapp"), digest("abc1234"));
    assert_eq!(counts(), (4, 1, 3, 0));

    // A-H61-4: a slow deploy of another resource, cancelled while it runs.
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "slow": 100 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let made = create(
        &mut alice,
        &workflow(
            json!({ "deploy": { "kind": "deploy", "on": on, "with": { "commit": "0ca1f00" } } }),
            json!([]),
        ),
    )
    .await;
    let id = made["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_on(&mut alice, &id, "res_e2ecancel").await;
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    let program_id = ever_one_programs::ProgramId::parse(&program).expect("a program id");
    let mut deploying = false;
    for _ in 0..super::looks(50) {
        engine
            .run_program(&program_id)
            .await
            .expect("run the program");
        let (_, view) = alice
            .call(Method::GET, &format!("/v1/flows/runs/{run}"), None)
            .await;
        deploying = view["steps"].as_array().is_some_and(|steps| {
            steps
                .iter()
                .any(|s| s["step"] == "deploy" && s["status"] == "running")
        });
        if deploying && counts() == (5, 2, 3, 0) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(deploying, "the deploy runs");
    assert_eq!(counts(), (5, 2, 3, 0), "applied at the target");
    for _ in 0..2 {
        let (status, canceled) = alice
            .call(Method::POST, &format!("/v1/flows/runs/{run}/cancel"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{canceled}");
    }
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "canceled", "{view}");
    assert_eq!(counts(), (5, 2, 3, 1), "one cancel reached the target");
    assert_eq!(serving("res_e2ecancel"), None);

    // Control: a finished run's cancel reaches nothing.
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "slow": 0 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let (run, program) = run_on(&mut alice, &id, "res_e2ecancel").await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    let (status, answer) = alice
        .call(Method::POST, &format!("/v1/flows/runs/{run}/cancel"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["canceled"], false, "{answer}");
    assert_eq!(counts(), (6, 3, 3, 1));
    assert_eq!(serving("res_e2ecancel"), digest("0ca1f00"));

    // A script whose `behavior` is not one is refused before it changes anything, so the deploy
    // below is not made to fail ten times.
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "fail": 10, "behavior": "sideways" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("not `sideways`"), "{refused}");

    // Applied is not running. A slow process: six looks before it is ready.
    fake.set_profile(
        &target,
        ever_one_plugin_deploy_fake::workload::Profile::Slow,
    );
    let made = create(
        &mut alice,
        &workflow(
            json!({ "deploy": { "kind": "deploy", "on": on, "with": { "commit": "5104e11" } } }),
            json!([]),
        ),
    )
    .await;
    let slow = made["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_on(&mut alice, &slow, "res_e2eslow").await;
    let program_id = ever_one_programs::ProgramId::parse(&program).expect("a program id");
    let before = observes();
    let mut seen = Vec::new();
    let deadline = std::time::Instant::now() + super::GIVE_UP;
    let view = loop {
        engine
            .run_program(&program_id)
            .await
            .expect("run the program");
        let (_, view) = alice
            .call(Method::GET, &format!("/v1/flows/runs/{run}"), None)
            .await;
        let looks = observes() - before;
        let step = step_status(&view, "deploy");
        if seen.last() != Some(&(looks, step.clone())) {
            seen.push((looks, step));
        }
        if view["status"] != "running" && view["status"] != "queued"
            || std::time::Instant::now() > deadline
        {
            break view;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(view["status"], "succeeded", "{view} {seen:?}");
    assert!(
        seen.iter()
            .any(|(looks, step)| *looks == 6 && step == "running"),
        "still running after four polls that saw it starting: {seen:?}"
    );
    assert_eq!(
        observes() - before,
        7,
        "a look before the apply, one after it, five polls: {seen:?}"
    );
    assert_eq!(serving("res_e2eslow"), digest("5104e11"));
    fake.set_profile(
        &target,
        ever_one_plugin_deploy_fake::workload::Profile::Normal,
    );

    // A process that crashes in a loop never becomes ready: the deploy fails.
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "behavior": "crash-loop" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let (run, program) = run_on(&mut alice, &slow, "res_e2ecrash").await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(step_status(&view, "deploy"), "failed", "{view}");
    assert!(
        view.to_string().contains("restarts over and over"),
        "{view}"
    );
    assert_eq!(serving("res_e2ecrash"), None, "nothing it ran ever served");

    // A process whose readiness probe fails is never ready either, but the target does not call it
    // degraded, so the deploy waits until its step's timeout.
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "behavior": "probe-fails" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let made = create(
        &mut alice,
        &workflow(
            json!({ "deploy": { "kind": "deploy", "on": on, "timeout": "3s",
                                "with": { "commit": "9b0be11" } } }),
            json!([]),
        ),
    )
    .await;
    let probed = made["workflow"]["id"].as_str().unwrap().to_owned();
    let before = observes();
    let (run, program) = run_on(&mut alice, &probed, "res_e2eprobe").await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(step_status(&view, "deploy"), "failed", "{view}");
    assert!(view.to_string().contains("timeout"), "{view}");
    assert!(
        !view.to_string().contains("restarts over and over"),
        "not degraded: {view}"
    );
    assert!(
        observes() - before > 2,
        "it kept looking until the timeout: {view}"
    );
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
}

/// Sets a configuration variable (`POST /v1/secrets/variables`).
#[cfg(feature = "plugin-flow-steps-core")]
async fn set_variable(client: &mut Client, body: Value) {
    let (status, out) = client
        .call(Method::POST, "/v1/secrets/variables", Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body} → {out}");
}

/// Imports `names` into the workspace as secrets, `value(name)` each, in one call, narrowed to
/// the environment name `narrowed` when given; every entry is created.
async fn import_secrets(
    client: &mut Client,
    narrowed: Option<&str>,
    names: &[String],
    value: impl Fn(&str) -> String,
) {
    let mut text = String::new();
    for name in names {
        text.push_str(name);
        text.push('=');
        text.push_str(&value(name));
        text.push('\n');
    }
    let (status, out) = client
        .call(
            Method::POST,
            "/v1/secrets/variables:import",
            Some(
                json!({ "workspace": true, "environment_name": narrowed, "apply": true,
                         "secret": names, "text": text }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(
        out["summary"]["create"],
        names.len(),
        "every entry created: {out}"
    );
}

/// The paged workspace secrets: a workspace with a thousand secret values at its own level, in
/// three places (a scope holds at most 500): 400 not narrowed, among them `WS_TOKEN`, which the
/// resource does not inherit, and 300 narrowed to each of two environment names the resource is not
/// in, among them `FILLER_900`. A step on the resource prints `WS_TOKEN` with the resource's own
/// secret and fails quoting both; a step on no resource prints `FILLER_900` from a service's
/// answer. No value is ever shown or stored: not in the run view (lines, step errors, the run's
/// reason), the stored lines or errors, the outbox or the audit rows; and the plain words are kept
/// (no marker withholds the lines: every value is read, with no limit). Control: a value set while
/// the run runs (after its first step started) is hidden from the lines after its event, which the
/// service's answer prints too.
#[cfg(feature = "plugin-flow-steps-core")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thousand_workspace_secrets_are_hidden_and_one_set_while_a_run_runs() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-many")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let digest = format!("sha256:{}", "a".repeat(64));
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": project["slug"], "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": format!("ghcr.io/acme/web@{digest}"),
                                   "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }] } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let resource_secret = format!("res-secret-{tag}-0123456789");
    let workspace_secret = format!("ws-secret-{tag}-0123456789");
    let filler = |name: &str| format!("{}-{tag}-0123456789", name.to_lowercase().replace('_', "-"));
    let late_secret = format!("late-secret-{tag}-0123456789");
    set_variable(&mut alice, json!({ "resource": web, "name": "DB_PASSWORD", "kind": "secret", "value": resource_secret })).await;
    // At workspace scope, not inherited (the default): the resource's configuration never has it.
    set_variable(&mut alice, json!({ "workspace": true, "name": "WS_TOKEN", "kind": "secret", "value": workspace_secret })).await;
    // 999 more, a thousand in all: 399 beside it, then 300 narrowed to each of two environment
    // names (a scope holds at most 500, and each import's entries are all created).
    let names: Vec<String> = (0..999).map(|i| format!("FILLER_{i:03}")).collect();
    import_secrets(&mut alice, None, &names[..399], filler).await;
    import_secrets(&mut alice, Some("staging"), &names[399..699], filler).await;
    import_secrets(&mut alice, Some("preview"), &names[699..], filler).await;
    let other_secret = filler("FILLER_900");
    // The fake deploy prints both secrets, waits three looks, then fails quoting them.
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "fail": 10, "slow": 3,
                         "say": format!("plain-word {resource_secret} {workspace_secret}") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    // The service answers with another workspace secret and the late one; the request expects
    // 404, so it fails.
    let port = answering_with(&format!("plain-word {other_secret} {late_secret}")).await;
    let doc = json!({
        "schema": "ever-flow/v1",
        "name": format!("Many secrets {}", ulid::Ulid::new()),
        "inputs": { "app": { "type": "resource", "required": true } },
        "settings": { "hosts": [format!("127.0.0.1:{port}")] },
        "steps": {
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" }, "with": { "commit": "abc1234" } },
            "call": { "kind": "http_request", "with": { "url": format!("http://127.0.0.1:{port}/"), "expect": "404" } }
        },
        "edges": [{ "from": "deploy", "to": "call", "when": "always" }]
    });
    let created = create(&mut alice, &doc).await;
    let id = created["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_on(&mut alice, &id, &web).await;
    // The deploy starts, prints, and waits for its first look: its lines were filtered.
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    engine
        .run_program(&ever_one_programs::ProgramId::parse(&program).expect("a program id"))
        .await
        .expect("run the program");
    let (_, started) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}"), None)
        .await;
    assert_eq!(step_status(&started, "deploy"), "running", "{started}");
    // Set while the run runs: its event moves the workspace's generation.
    set_variable(
        &mut alice,
        json!({ "workspace": true, "name": "LATE_TOKEN", "kind": "secret", "value": late_secret }),
    )
    .await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(step_status(&view, "deploy"), "failed");
    assert_eq!(step_status(&view, "call"), "failed");
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");

    // No secret is shown or stored anywhere.
    let shown = format!("{view} {logs}");
    for secret in [
        &workspace_secret,
        &resource_secret,
        &other_secret,
        &late_secret,
    ] {
        assert!(
            !shown.contains(secret.as_str()),
            "{secret} shown in the run view or its lines: {shown}"
        );
        let stored: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM p_flows.run_logs l WHERE l.run_id = $1 AND strpos(l.line, $2) > 0)
                  + (SELECT count(*) FROM p_flows.run_steps s WHERE s.run_id = $1
                        AND strpos(coalesce(s.error, ''), $2) > 0)
                  + (SELECT count(*) FROM p_flows.runs r WHERE r.id = $1
                        AND strpos(coalesce(r.reason, ''), $2) > 0)",
        )
        .bind(&run)
        .bind(secret)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert_eq!(
            stored, 0,
            "{secret} in a stored line, step error or run reason"
        );
        let held: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM one_outbox o WHERE strpos(o.data::text, $1) > 0)
                  + (SELECT count(*) FROM one_audit a WHERE strpos(a.data::text, $1) > 0)",
        )
        .bind(secret)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert_eq!(held, 0, "{secret} in an event or an audit row");
    }

    // The plain words are kept: every value was read, none withheld the lines.
    let lines_of = |step: &str| -> Vec<String> {
        logs["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["step"] == step)
            .map(|l| l["line"].as_str().unwrap().to_owned())
            .collect()
    };
    for step in ["deploy", "call"] {
        let lines = lines_of(step);
        assert!(
            lines.iter().any(|line| line.contains("plain-word")),
            "{step}: {logs}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("withheld")),
            "{step}: {logs}"
        );
    }
    let error = view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["step"] == "deploy")
        .and_then(|s| s["error"].as_str())
        .unwrap_or_default()
        .to_owned();
    assert!(
        error.contains("plain-word") && !error.contains("withheld"),
        "{error}"
    );
}

/// An app resource `web` of a fresh project, for steps to act on.
async fn web_resource(client: &mut Client, tag: &str) -> String {
    let (status, project) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let digest = format!("sha256:{}", "a".repeat(64));
    let (status, web) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": project["slug"], "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": format!("ghcr.io/acme/web@{digest}"),
                                   "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }] } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    web["id"].as_str().unwrap().to_owned()
}

/// Sets a workspace secret `name` to `value` as `client`: the answer's status and body.
async fn set_workspace_secret(client: &mut Client, name: &str, value: &str) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(json!({ "workspace": true, "name": name, "kind": "secret", "value": value })),
        )
        .await
}

/// Sets the resource `resource`'s secret file `name` (mounted at `/run/<name>.json`) to `content`
/// as `client`: the answer's status and body.
async fn set_secret_file(
    client: &mut Client,
    resource: &str,
    name: &str,
    content: &str,
) -> (StatusCode, Value) {
    let mount = format!("/run/{}.json", name.to_lowercase());
    let body = json!({ "resource": resource, "name": name, "kind": "file", "value": content,
                       "file": { "mount_path": mount, "secret": true } });
    client
        .call(Method::POST, "/v1/secrets/variables", Some(body))
        .await
}

/// A workflow whose one step deploys the input `app` (the fake deploy, scripted by the caller),
/// saved by `client`: its id.
async fn deploy_workflow(client: &mut Client) -> String {
    let doc = json!({
        "schema": "ever-flow/v1",
        "name": format!("Deploy {}", ulid::Ulid::new()),
        "inputs": { "app": { "type": "resource", "required": true } },
        "steps": {
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" }, "with": { "commit": "abc1234" } }
        }
    });
    let created = create(client, &doc).await;
    created["workflow"]["id"].as_str().unwrap().to_owned()
}

/// Asserts `secret` is in none of the run's shown text (`shown`: its view and its lines), its
/// stored lines, step errors and reason, and no event or audit row.
async fn assert_hidden(app: &App, run: &str, shown: &str, secret: &str) {
    assert!(
        !shown.contains(secret),
        "{secret} shown in the run view or its lines: {shown}"
    );
    let stored: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM p_flows.run_logs l WHERE l.run_id = $1 AND strpos(l.line, $2) > 0)
              + (SELECT count(*) FROM p_flows.run_steps s WHERE s.run_id = $1
                    AND strpos(coalesce(s.error, ''), $2) > 0)
              + (SELECT count(*) FROM p_flows.runs r WHERE r.id = $1
                    AND strpos(coalesce(r.reason, ''), $2) > 0)
              + (SELECT count(*) FROM one_outbox o WHERE strpos(o.data::text, $2) > 0)
              + (SELECT count(*) FROM one_audit a WHERE strpos(a.data::text, $2) > 0)",
    )
    .bind(run)
    .bind(secret)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        stored, 0,
        "{secret} in a stored line, step error, run reason, event or audit row"
    );
}

/// The deploy step's error in a run view.
fn deploy_error(view: &Value) -> String {
    view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["step"] == "deploy")
        .and_then(|s| s["error"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Two sets of one workspace secret race. Both read the variable before either changes it (the test
/// holds its row until both wrote their value to the backend); the one that commits second is
/// refused (`changed-meanwhile`) after its write, so the backend's latest is a value no step gets.
/// A step prints the value that stuck, the version the row pins: it is hidden, in its lines and its
/// error. Controls: the race went as described (one set answered 200, the other 409, the row pins
/// version 2 while the backend holds 3), and the plain words are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_value_that_stuck_after_two_racing_sets_is_hidden() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let email = unique("flows-race");
    let (mut alice, ws) = owner(&app, &email).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let web = web_resource(&mut alice, &tag).await;
    let value = |n: &str| format!("raced-{n}-{tag}-0123456789");
    let (status, set) = set_workspace_secret(&mut alice, "RACED_TOKEN", &value("first")).await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let id = set["variable"]["id"].as_str().unwrap().to_owned();
    let pool = app.inspect().clone();
    let versions = || {
        let (pool, id) = (pool.clone(), id.clone());
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM p_secrets_ever.secret_versions WHERE scope = $1",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let until = |want: i64| async move {
        for _ in 0..super::looks(50) {
            if versions().await == want {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the backend never held {want} versions");
    };
    until(1).await;

    // The row is held: each set reads it, writes its backend, then waits for the row.
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM p_secrets.variables WHERE id = $1 FOR UPDATE")
        .bind(&id)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let mut bob = app.sign_in(&email).await;
    switch_to(&mut bob, ws).await;
    let racing = |mut client: Client, to: String| {
        tokio::spawn(async move {
            let answer = set_workspace_secret(&mut client, "RACED_TOKEN", &to).await;
            (client, answer)
        })
    };
    let stuck = value("stuck");
    let first = racing(alice, stuck.clone());
    until(2).await;
    let second = racing(bob, value("lost"));
    until(3).await;
    held.rollback().await.unwrap();
    let (mut alice, (status, out)) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{out}");
    let (_, (status, out)) = second.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{out}");
    assert!(out.to_string().contains("changed-meanwhile"), "{out}");
    let pinned: Option<String> =
        sqlx::query_scalar("SELECT value_version FROM p_secrets.variables WHERE id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        pinned.as_deref(),
        Some("2"),
        "the row pins the value that stuck"
    );

    // The fake deploy prints the value that stuck, then fails quoting it.
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "fail": 10, "say": format!("plain-word {stuck}") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let workflow = deploy_workflow(&mut alice).await;
    let (run, program) = run_on(&mut alice, &workflow, &web).await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(step_status(&view, "deploy"), "failed", "{view}");
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    assert_hidden(&app, &run, &format!("{view} {logs}"), &stuck).await;
    assert!(
        logs.to_string().contains("plain-word") && deploy_error(&view).contains("plain-word"),
        "{logs} {view}"
    );
}

/// A value a running step read stays hidden after it is replaced or removed while the run runs. The
/// deploy prints two workspace secrets when it starts; then one is set again and the other unset
/// (each moves the workspace's generation, so the redactor is built again); then the deploy fails
/// quoting both. Both stay hidden: they were retired after the run started (the rule: values
/// retired since the oldest running run began). Control: the plain words are kept, and no marker
/// withholds the lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_replaced_or_removed_while_a_run_runs_stay_hidden() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-retired")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let web = web_resource(&mut alice, &tag).await;
    let old = format!("old-token-{tag}-0123456789");
    let gone = format!("gone-token-{tag}-0123456789");
    let (status, out) = set_workspace_secret(&mut alice, "OLD_TOKEN", &old).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = set_workspace_secret(&mut alice, "GONE_TOKEN", &gone).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let gone_id = out["variable"]["id"].as_str().unwrap().to_owned();
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "fail": 10, "slow": 3,
                         "say": format!("plain-word {old} {gone}") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let workflow = deploy_workflow(&mut alice).await;
    let (run, program) = run_on(&mut alice, &workflow, &web).await;
    // The deploy starts and prints both, then waits for its first look.
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    engine
        .run_program(&ever_one_programs::ProgramId::parse(&program).expect("a program id"))
        .await
        .expect("run the program");
    let (_, started) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}"), None)
        .await;
    assert_eq!(step_status(&started, "deploy"), "running", "{started}");
    // While it runs: one is set again, the other unset.
    let new = format!("new-token-{tag}-0123456789");
    let (status, out) = set_workspace_secret(&mut alice, "OLD_TOKEN", &new).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = alice
        .call(
            Method::DELETE,
            &format!("/v1/secrets/variables/{gone_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(step_status(&view, "deploy"), "failed", "{view}");
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let shown = format!("{view} {logs}");
    for secret in [&old, &gone, &new] {
        assert_hidden(&app, &run, &shown, secret).await;
    }
    let error = deploy_error(&view);
    assert!(
        error.contains("plain-word") && !error.contains("withheld"),
        "{error}"
    );
    assert!(!logs.to_string().contains("withheld"), "{logs}");
}

/// Spec 082 / H61: values hosted in OpenBao (a KV version 2 mount) stay hidden from a run going
/// when they are set again or rotated. The deploy prints a secret and a generated value, both
/// hosted there, when it starts; while it runs the secret is set again and the generated value
/// rotated; then the deploy fails quoting both. Both stay hidden: each row pinned the version its
/// write made, so the set and the rotation recorded the versions they replaced. Without versions,
/// the rows would pin none, nothing would be recorded, and the failure would show both in plain
/// text. Control: the plain words are kept, and no marker withholds the lines.
#[cfg(feature = "plugin-secrets-openbao")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: a set and a rotation while a run runs"
)]
async fn openbao_values_set_again_or_rotated_while_a_run_runs_stay_hidden() {
    // The backend's token comes from a variable its settings name; CI sets this one.
    const TOKEN_ENV: &str = "ONE_E2E_HOSTING_URL_KEY";
    let Some(token) = std::env::var(TOKEN_ENV)
        .ok()
        .filter(|t| !t.trim().is_empty())
    else {
        assert!(std::env::var_os("CI").is_none(), "CI sets {TOKEN_ENV}");
        eprintln!("{TOKEN_ENV} not set; skipping");
        return;
    };
    let (kv, addr) =
        super::openbao_kv::KvStandIn::start(&token, super::openbao_kv::Engine::KvV2 { kept: 0 })
            .await;
    let Some(app) = app_with(
        URL,
        json!({ "flow-steps-fake": { "enabled": true },
                "secrets-openbao": { "addr": addr, "token_env": TOKEN_ENV } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-retired-bao")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let web = web_resource(&mut alice, &tag).await;
    let old = format!("old-bao-token-{tag}-0123456789");
    let hosted = |name: &str, value: &str| {
        json!({ "workspace": true, "name": name, "kind": "secret", "value": value,
                "backend": "openbao" })
    };
    let (status, out) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(hosted("BAO_TOKEN", &old)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let token_id = out["variable"]["id"].as_str().unwrap().to_owned();
    let (status, out) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(
                json!({ "workspace": true, "name": "BAO_KEY", "backend": "openbao",
                         "generator": { "type": "password", "length": 40 } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let key_id = out["variable"]["id"].as_str().unwrap().to_owned();
    let made = kv
        .latest("BAO_KEY")
        .expect("the generated value, in OpenBao");
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "fail": 10, "slow": 3,
                         "say": format!("plain-word {old} {made}") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let workflow = deploy_workflow(&mut alice).await;
    let (run, program) = run_on(&mut alice, &workflow, &web).await;
    // The deploy starts and prints both, then waits for its first look.
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    engine
        .run_program(&ever_one_programs::ProgramId::parse(&program).expect("a program id"))
        .await
        .expect("run the program");
    let (_, started) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}"), None)
        .await;
    assert_eq!(step_status(&started, "deploy"), "running", "{started}");
    // While it runs: the secret is set again, the generated value rotated.
    let new = format!("new-bao-token-{tag}-0123456789");
    let (status, out) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(hosted("BAO_TOKEN", &new)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = alice
        .call(
            Method::POST,
            &format!("/v1/secrets/variables/{key_id}:rotate"),
            Some(json!({ "confirm": "BAO_KEY" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let remade = kv.latest("BAO_KEY").expect("the rotated value, in OpenBao");
    assert_ne!(remade, made, "rotated");
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(step_status(&view, "deploy"), "failed", "{view}");
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let shown = format!("{view} {logs}");
    for secret in [&old, &new, &made, &remade] {
        assert_hidden(&app, &run, &shown, secret).await;
    }
    let error = deploy_error(&view);
    assert!(
        error.contains("plain-word") && !error.contains("withheld"),
        "{error}"
    );
    assert!(!logs.to_string().contains("withheld"), "{logs}");
    // What made it so: each row pins the version its last write made, and the versions replaced
    // are recorded.
    let ids = vec![token_id, key_id];
    let pinned: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT name, value_version FROM p_secrets.variables WHERE id = ANY($1) ORDER BY name",
    )
    .bind(&ids)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let retired: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT name, value_version FROM p_secrets.retired_values
          WHERE variable_id = ANY($1) ORDER BY name, seq",
    )
    .bind(&ids)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let at = |version: &str| Some(version.to_owned());
    assert_eq!(
        (pinned, retired),
        (
            vec![("BAO_KEY".into(), at("2")), ("BAO_TOKEN".into(), at("2"))],
            vec![("BAO_KEY".into(), at("1")), ("BAO_TOKEN".into(), at("1"))],
        ),
        "(the versions pinned, the versions retired)"
    );
}

/// A replay of a run that began more than seven days ago is refused, `replay_too_old`, on both
/// surfaces (the route answers 409; the MCP tool answers an error), and no run is made. Control: a
/// replay of the run when it began six days ago starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_of_a_run_that_began_over_seven_days_ago_is_refused() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-replay-old")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let web = web_resource(&mut alice, &tag).await;
    let workflow = deploy_workflow(&mut alice).await;
    let (run, program) = run_on(&mut alice, &workflow, &web).await;
    drive(&app, &mut alice, &run, &program).await;
    let began = |days: i32| {
        sqlx::query(
            "UPDATE p_flows.runs SET created_at = now() - make_interval(days => $2),
                                     started_at = now() - make_interval(days => $2)
              WHERE id = $1",
        )
        .bind(run.clone())
        .bind(days)
        .execute(app.inspect())
    };
    let runs = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM p_flows.runs WHERE workflow_id = $1")
            .bind(workflow.clone())
            .fetch_one(app.inspect())
    };
    began(8).await.unwrap();
    let made = runs().await.unwrap();
    let (status, answer) = alice
        .call(
            Method::POST,
            &format!("/v1/flows/runs/{run}/replay"),
            Some(json!({ "from": "deploy" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer.to_string().contains("replay_too_old"), "{answer}");
    let (_, answer) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "flows__replay", "arguments": { "run": run, "from": "deploy" } } }),
            ),
        )
        .await;
    assert_eq!(answer["result"]["isError"], true, "{answer}");
    assert!(answer.to_string().contains("replay_too_old"), "{answer}");
    assert_eq!(runs().await.unwrap(), made, "no run made");
    // Control: six days.
    began(6).await.unwrap();
    let (status, answer) = alice
        .call(
            Method::POST,
            &format!("/v1/flows/runs/{run}/replay"),
            Some(json!({ "from": "deploy" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "control: {answer}");
    assert_eq!(runs().await.unwrap(), made + 1, "control");
}

/// A secret file's content lives in its backend like a secret's, so it is retired too. The deploys'
/// resource has two secret files; the first deploy prints both contents when it starts; while it
/// runs one file is set again and the other unset; then the second deploy starts and prints them
/// again, with the new content. A filter reads its resources' values again once the workspace's
/// generation moved, so only the retired record still holds the old contents. Both stay hidden, and
/// so does the new one: the second deploy's line holds two `CREDS` markers. Control: the plain
/// words are kept, and no marker withholds the lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_files_replaced_or_unset_while_a_run_runs_stay_hidden() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-retired-files")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let web = web_resource(&mut alice, &tag).await;
    let old = format!("old-creds-{tag}-0123456789");
    let gone = format!("gone-creds-{tag}-0123456789");
    let (status, out) = set_secret_file(&mut alice, &web, "CREDS", &old).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = set_secret_file(&mut alice, &web, "GONE_CREDS", &gone).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let gone_id = out["variable"]["id"].as_str().unwrap().to_owned();
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "slow": 3, "say": format!("plain-word {old} {gone}") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let deploy = json!({ "kind": "deploy", "on": { "resource": "{{inputs.app}}" },
                         "with": { "commit": "abc1234" } });
    let created = create(
        &mut alice,
        &json!({
            "schema": "ever-flow/v1",
            "name": format!("Deploy twice {}", ulid::Ulid::new()),
            "inputs": { "app": { "type": "resource", "required": true } },
            "steps": { "deploy": deploy, "again": deploy },
            "edges": [{ "from": "deploy", "to": "again", "when": "success" }]
        }),
    )
    .await;
    let workflow = created["workflow"]["id"].as_str().unwrap().to_owned();
    let (run, program) = run_on(&mut alice, &workflow, &web).await;
    // The first deploy starts and prints both, then waits for its first look.
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    engine
        .run_program(&ever_one_programs::ProgramId::parse(&program).expect("a program id"))
        .await
        .expect("run the program");
    let (_, started) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}"), None)
        .await;
    assert_eq!(step_status(&started, "deploy"), "running", "{started}");
    // While it runs: one file is set again, the other unset.
    let new = format!("new-creds-{tag}-0123456789");
    let (status, out) = set_secret_file(&mut alice, &web, "CREDS", &new).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = alice
        .call(
            Method::DELETE,
            &format!("/v1/secrets/variables/{gone_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    // The second deploy prints the new content too.
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(
                json!({ "kind": "deploy", "slow": 3, "say": format!("plain-word {old} {gone} {new}") }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(step_status(&view, "again"), "succeeded", "{view}");
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let shown = format!("{view} {logs}");
    for secret in [&old, &gone, &new] {
        assert_hidden(&app, &run, &shown, secret).await;
    }
    let said = logs.to_string();
    assert_eq!(said.matches("plain-word").count(), 2, "{logs}");
    assert!(!said.contains("withheld"), "{logs}");
    // Control: the second deploy printed the new content as well, hidden as the old one is.
    let again: Vec<&str> = logs["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["step"] == "again")
        .filter_map(|l| l["line"].as_str())
        .filter(|l| l.contains("plain-word"))
        .collect();
    assert!(
        again.len() == 1 && again[0].matches("[redacted:CREDS]").count() == 2,
        "{logs}"
    );
}

/// A step's log keeps one line per entry and filters each on its own, so a value that spans lines
/// is hidden line by line. The deploy's resource has three secret files: a private key, JSON
/// credentials, and a one-line token ending in a newline, as files do. The deploy prints the three,
/// which reach its log one line each. Every line of 8 bytes or more stays hidden. Controls: the
/// plain words around them are kept, each a line of its own (the step printed line by line); a lone
/// `}` is kept (it hides nothing); the key's block goes, its END armor line with it, its marker in
/// place of its BEGIN line and a note of the lines that went; no marker withholds the lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_file_printed_line_by_line_stays_hidden() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-multi-line")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let web = web_resource(&mut alice, &tag).await;
    let key = format!(
        "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC{tag}AKcwggSjAgEAAoIBAQC7\n\
         Zm9vYmFyYmF6cXV4cXV1eGNvcmdl{tag}Z3JhdWx0Z2FycGx5d2FsZG8=\n-----END PRIVATE KEY-----\n"
    );
    let creds = format!(
        "{{\n  \"account\": \"deployer-{tag}@example.com\",\n  \"token\": \"tok-{tag}-0123456789abcdef\"\n}}\n"
    );
    let token = format!("tok-{tag}-one-line-0123\n");
    for (name, content) in [("KEY", &key), ("CREDS", &creds), ("TOKEN", &token)] {
        let (status, out) = set_secret_file(&mut alice, &web, name, content).await;
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    let say = format!("plain-word\n{key}{creds}{token}plain-end");
    let (status, scripted) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "kind": "deploy", "say": say })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scripted}");
    let workflow = deploy_workflow(&mut alice).await;
    let (run, program) = run_on(&mut alice, &workflow, &web).await;
    let view = drive(&app, &mut alice, &run, &program).await;
    assert_eq!(step_status(&view, "deploy"), "succeeded", "{view}");
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let shown = format!("{view} {logs}");
    for content in [&key, &creds, &token] {
        for line in content
            .lines()
            .map(str::trim)
            .filter(|line| line.len() >= 8 && !line.starts_with("-----"))
        {
            assert_hidden(&app, &run, &shown, line).await;
        }
    }
    let lines: Vec<&str> = logs["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["line"].as_str())
        .collect();
    for kept in ["plain-word", "plain-end", "[redacted:private-key]", "}"] {
        assert!(lines.contains(&kept), "{kept}: {logs}");
    }
    // The key's block goes, its END armor line with it, and a note says so.
    assert!(!lines.contains(&"-----END PRIVATE KEY-----"), "{logs}");
    assert!(
        lines
            .iter()
            .any(|l| l.ends_with(" of a private key block dropped]")),
        "{logs}"
    );
    assert!(lines.iter().all(|l| !l.contains("withheld")), "{logs}");
}

/// An answer's excerpt is cut once it is filtered, so a cut never leaves a part of a secret value
/// in the line. A service answers with a workspace secret's value across the 4 KiB point: no part
/// of it is in the logged line, which keeps at most 4 KiB of the answer. Control: a plain answer
/// longer than 4 KiB is cut at 4 KiB, as before.
#[cfg(feature = "plugin-flow-steps-core")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answers_excerpt_cut_through_a_secret_keeps_no_part_of_it() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-excerpt")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let secret = format!("cut-secret-{tag}-0123456789");
    let (status, set) = set_workspace_secret(&mut alice, "CUT_TOKEN", &secret).await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let words = |n: usize| "plain-word ".repeat(n / 11 + 1)[..n].to_owned();
    // The value starts ten bytes before the 4 KiB point.
    let across = format!("{}{secret} plain-tail", words(4096 - 10));
    let plain = format!("{}plain-tail", words(5000));
    let mut answers = Vec::new();
    for body in [&across, &plain] {
        let port = answering_with(body).await;
        let doc = json!({
            "schema": "ever-flow/v1",
            "name": format!("Excerpt {}", ulid::Ulid::new()),
            "settings": { "hosts": [format!("127.0.0.1:{port}")] },
            "steps": {
                "call": { "kind": "http_request", "with": { "url": format!("http://127.0.0.1:{port}/") } }
            }
        });
        let created = create(&mut alice, &doc).await;
        let id = created["workflow"]["id"].as_str().unwrap().to_owned();
        let (status, started) = alice
            .call(
                Method::POST,
                &format!("/v1/flows/{id}/run"),
                Some(json!({})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let run = started["run"].as_str().unwrap().to_owned();
        let program = started["program"].as_str().unwrap().to_owned();
        let view = drive(&app, &mut alice, &run, &program).await;
        assert_eq!(step_status(&view, "call"), "succeeded", "{view}");
        let (status, logs) = alice
            .call(Method::GET, &format!("/v1/flows/runs/{run}/logs"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{logs}");
        let line = logs["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l["line"].as_str())
            .find(|l| l.starts_with("answer: "))
            .unwrap_or_else(|| panic!("no answer line: {logs}"))
            .to_owned();
        answers.push((run, line));
    }
    let (run, line) = &answers[0];
    let end = line
        .get(line.len().saturating_sub(40)..)
        .unwrap_or_default();
    assert!(!line.contains(&secret[..10]), "a part of the value: …{end}");
    assert!(
        line.len() <= "answer: ".len() + 4096,
        "{} bytes: …{end}",
        line.len()
    );
    assert_hidden(&app, run, line, &secret).await;
    // Control: a plain answer is cut at 4 KiB, as before.
    assert_eq!(answers[1].1, format!("answer: {}", &plain[..4096]));
}

/// Emits a `fake.event` with `data` (`POST /v1/flow-steps-fake/script`): the committed event's id.
async fn emit(client: &mut Client, data: Value) -> String {
    let (status, out) = client
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "event": data })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    out["event"].as_str().unwrap().to_owned()
}

/// Reads the committed event `id` from the outbox and hands it to this app's trigger consumer,
/// as the worker does. The test does not drain the consumers: another test's app shares this
/// database and the consumer's cursor, and one built without the fake plugin passes over a
/// `fake.event` (it does not want it). Whichever app handles the event too, it starts its runs
/// once.
async fn deliver_committed(app: &App, id: &str) {
    use sqlx::Row as _;
    let row = sqlx::query(
        "SELECT id, seq, topic, event_type, data, created_at FROM one_outbox WHERE id = $1",
    )
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let event = ever_one_core::Event::new(
        ulid::Ulid::from_string(&row.get::<String, _>("id")).unwrap(),
        row.get::<i64, _>("seq").unsigned_abs(),
        row.get::<String, _>("topic"),
        row.get::<String, _>("event_type"),
        row.get::<time::OffsetDateTime, _>("created_at"),
        row.get::<Value, _>("data"),
    );
    deliver(app, &event).await;
}

/// Hands `event` to this app's trigger consumer, which records it in its workspace's inbox, then
/// runs that workspace's `flows.inbox` program, as the worker does.
async fn deliver(app: &App, event: &ever_one_core::Event) {
    let consumer = app.consumer("flows.triggers");
    assert!(consumer.wants(&event.event_type));
    consumer.handle(event).await.unwrap();
    if let Some(workspace) = ever_one_flow_api::trigger::topic_workspace(event) {
        take_inboxes(app, &[workspace]).await;
    }
}

/// Runs the `flows.inbox` program of each of `workspaces` that has one, as the worker does: each
/// takes its workspace's events in order and ends once its inbox is empty.
async fn take_inboxes(app: &App, workspaces: &[WorkspaceId]) {
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    for workspace in workspaces {
        let program: Option<Option<String>> = sqlx::query_scalar(
            "SELECT program_id FROM p_flows.inbox_drains WHERE workspace_id = $1",
        )
        .bind(workspace.to_string())
        .fetch_optional(app.inspect())
        .await
        .unwrap();
        if let Some(Some(program)) = program {
            let id = ever_one_programs::ProgramId::parse(&program).expect("a program id");
            engine
                .run_program(&id)
                .await
                .expect("run the inbox program");
        }
    }
}

/// The runs of workflow `id`, newest first (`GET /v1/flows/runs`).
async fn runs_of(client: &mut Client, id: &str) -> Vec<Value> {
    let (status, list) = client
        .call(Method::GET, &format!("/v1/flows/runs?workflow={id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list["runs"].as_array().unwrap().clone()
}

/// On the assembled app, the durable consumer `flows.triggers` starts a run for a committed
/// `fake.event` a workflow's trigger matches, keeping only the fields the kind declares, and the
/// run goes to its end on the stand-ins; an event the filter does not match starts nothing. While
/// the event's subject is held a dropping trigger records its run `skipped` (`held`). Control: the
/// same event about a subject nobody holds starts a run. Every event goes through the outbox: the
/// fake's hold is the process's one (`flow_steps_fake::shared`), so whichever app of this process
/// takes an event from the outbox first sees the same hold. The earlier matching event, delivered
/// again once the dropping workflow exists (as a worker whose cursor is still behind it does, which
/// `e2e-roles` met on CI), starts nothing of it: it was committed before that workflow was saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_committed_event_starts_the_runs_its_triggers_match() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-events")).await;
    let name = unique("pushed");
    let document = |hold: Option<&str>| {
        let mut trigger = json!({ "kind": "fake.event", "filter": { "name": name } });
        if let Some(rule) = hold {
            trigger["hold"] = json!(rule);
        }
        json!({
            "schema": "ever-flow/v1",
            "name": format!("On a fake event {}", ulid::Ulid::new()),
            "triggers": [trigger],
            "steps": {
                "backup": { "kind": "backup", "on": { "resource": "res_e2eapp" }, "with": { "scope": "databases" } }
            }
        })
    };
    let created = create(&mut alice, &document(None)).await;
    let id = created["workflow"]["id"].as_str().unwrap().to_owned();
    let other = emit(&mut alice, json!({ "name": unique("other") })).await;
    let matching = emit(
        &mut alice,
        json!({ "name": name, "bucket": "b1", "token": "not-declared" }),
    )
    .await;
    deliver_committed(&app, &other).await;
    deliver_committed(&app, &matching).await;
    let runs = runs_of(&mut alice, &id).await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(
        runs[0]["trigger"],
        json!({ "kind": "fake.event", "fields": { "name": name, "bucket": "b1" } }),
        "only the declared fields"
    );
    let view = drive(
        &app,
        &mut alice,
        runs[0]["id"].as_str().unwrap(),
        runs[0]["program"].as_str().unwrap(),
    )
    .await;
    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(step_status(&view, "backup"), "succeeded");

    // A dropping trigger while the event's subject is held.
    let dropping = create(&mut alice, &document(Some("drop"))).await;
    let dropping = dropping["workflow"]["id"].as_str().unwrap().to_owned();
    // The earlier event, delivered again: committed before this workflow was saved.
    deliver_committed(&app, &matching).await;
    let held = json!({ "kind": "resource", "id": "res_e2eheld" });
    let (status, out) = alice
        .call(
            Method::POST,
            "/v1/flow-steps-fake/script",
            Some(json!({ "hold": held })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let about_held = emit(&mut alice, json!({ "name": name, "subject": held })).await;
    deliver_committed(&app, &about_held).await;
    // Control: a subject nobody holds.
    let free = json!({ "kind": "resource", "id": "res_e2efree" });
    let about_free = emit(&mut alice, json!({ "name": name, "subject": free })).await;
    deliver_committed(&app, &about_free).await;
    let runs = runs_of(&mut alice, &dropping).await;
    let seen: Vec<(&str, Option<&str>)> = runs
        .iter()
        .rev()
        .map(|r| (r["status"].as_str().unwrap(), r["reason"].as_str()))
        .collect();
    assert_eq!(seen.len(), 2, "{runs:?}");
    assert_eq!(seen[0], ("skipped", Some("held")), "{runs:?}");
    assert_ne!(seen[1].0, "skipped", "{runs:?}");
}

/// `flows.triggers` under a name of the test's own, so the worker's pass keeps a cursor of its
/// own (a new consumer starts at "now"), handing over only the events of the test's workspaces:
/// the pass is the worker's, and no other test's app takes these events from this cursor.
struct OwnTriggers {
    name: &'static str,
    inner: std::sync::Arc<dyn ever_one_plugin_api::EventConsumer>,
    topics: Vec<String>,
    handed: std::sync::Mutex<Vec<String>>,
}

impl OwnTriggers {
    fn handed(&self) -> Vec<String> {
        self.handed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait::async_trait]
impl ever_one_plugin_api::EventConsumer for OwnTriggers {
    fn name(&self) -> &'static str {
        self.name
    }

    fn wants(&self, event_type: &str) -> bool {
        self.inner.wants(event_type)
    }

    async fn handle(&self, event: &ever_one_core::Event) -> Result<(), ever_one_core::OneError> {
        self.handed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.event_type.clone());
        if !self.topics.contains(&event.topic) {
            return Ok(());
        }
        self.inner.handle(event).await
    }
}

/// `flows.triggers` through the worker's own pass (`consume_once`: its cursor, the event types it
/// wants). An event that can never fire (a debounce key no index row can hold) is recorded as a
/// `refused` run of its workflow and the pass moves on: an event of another workspace committed
/// after it starts its run, and the worker dead-letters nothing. Otherwise its failure would keep
/// the one cursor every workspace shares before the event for at least 8 passes and 2 minutes. Such
/// a key is refused at once with its own reason (`bucket_key_too_long`), before any firing fails,
/// and the test drives passes until both its events have been taken, with a deadline, rather than a
/// fixed three (on a busy shared database three batches may not reach them). A firing that fails is
/// tried only through the harness's `deliver` (crash
/// `a_failure_that_would_repeat_refuses_the_event_at_once`,
/// `a_transient_error_never_refuses_an_event`). The pass hands over only the types the consumer
/// wants (a workflow's save event is read, not handed over).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_event_holds_back_no_other_workspaces_triggers() {
    use ever_one_plugin_api::EventConsumer as _;
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, poisoned_ws) = owner(&app, &unique("flows-poison")).await;
    let (mut bob, after_ws) = owner(&app, &unique("flows-after")).await;
    let pool = &app.assembled.state.pool;
    let own = OwnTriggers {
        name: Box::leak(format!("flows.triggers.e2e.{}", ulid::Ulid::new()).into_boxed_str()),
        inner: app.consumer("flows.triggers"),
        topics: vec![
            format!("flows-fake:{poisoned_ws}"),
            format!("flows-fake:{after_ws}"),
        ],
        handed: std::sync::Mutex::new(Vec::new()),
    };
    // The first pass sets the cursor to now.
    crate::worker::consume_once(pool, &own, crate::worker::WhenBusy::Wait)
        .await
        .unwrap();
    let (poisoned, after) = (unique("poisoned"), unique("after"));
    let on = |name: &str, debounce: Option<&str>| {
        let mut trigger = json!({ "kind": "fake.event", "filter": { "name": name } });
        if let Some(debounce) = debounce {
            trigger["debounce"] = json!(debounce);
        }
        json!({
            "schema": "ever-flow/v1",
            "name": format!("On a fake event {}", ulid::Ulid::new()),
            "triggers": [trigger],
            "steps": {
                "backup": { "kind": "backup", "on": { "resource": "res_e2eapp" }, "with": { "scope": "databases" } }
            }
        })
    };
    let failing = create(&mut alice, &on(&poisoned, Some("30s"))).await["workflow"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let starting = create(&mut bob, &on(&after, None)).await["workflow"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // About 13 000 characters that barely compress: more than an index row holds (2 704 bytes).
    let key: String = (0..500).map(|_| ulid::Ulid::new().to_string()).collect();
    emit(&mut alice, json!({ "name": poisoned, "bucket": key })).await;
    emit(&mut bob, json!({ "name": after })).await;
    super::wait_for_the_horizon(pool).await;
    let (mut read, mut passes, mut failed) = (0, 0, Vec::new());
    // Passes until both events have been taken (each leaves a run), or the deadline.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while (runs_of(&mut bob, &starting).await.is_empty()
        || runs_of(&mut alice, &failing).await.is_empty())
        && std::time::Instant::now() < deadline
    {
        match crate::worker::consume_once(pool, &own, crate::worker::WhenBusy::Wait).await {
            Ok(n) => read += n,
            Err(e) => failed.push(e.to_string()),
        }
        // The pass records the events in their workspaces' inboxes; their programs take them, as
        // the worker's program loop does.
        take_inboxes(&app, &[poisoned_ws, after_ws]).await;
        passes += 1;
    }
    let started = runs_of(&mut bob, &starting).await;
    assert_eq!(
        started.len(),
        1,
        "the other workspace's event, committed after the failing one, started its run \
         ({passes} passes, failures: {failed:?})"
    );
    assert!(failed.is_empty(), "{failed:?}");
    let recorded = runs_of(&mut alice, &failing).await;
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0]["status"], "refused", "{recorded:?}");
    let reason = recorded[0]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.starts_with("bucket_key_too_long") && !reason.contains(&key[..26]),
        "refused at once, naming no part of the key: {recorded:?}"
    );
    let dead: i64 =
        sqlx::query_scalar("SELECT count(*) FROM one_consumer_failures WHERE consumer = $1")
            .bind(own.name)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(dead, 0, "flows recorded the failure itself");
    // Only what the consumer wants is handed over; the workflows' saves were read too.
    let handed = own.handed();
    assert!(handed.iter().all(|t| own.wants(t)), "{handed:?}");
    assert!(read > handed.len(), "read {read}, handed {handed:?}");
}

/// A hook's `X-Ever-Signature-256` for `body` signed with `secret` at `at` (Unix seconds).
fn hook_signature(secret: &str, at: i64, body: &[u8]) -> String {
    let mut message = at.to_string().into_bytes();
    message.push(b'.');
    message.extend_from_slice(body);
    format!(
        "sha256={}",
        ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), &message)
    )
}

/// On the assembled app, a webhook trigger's address is on the root router, with no session. An
/// unsigned call answers 401 and starts nothing; a signed one answers 202 and its run goes to its
/// end with only the body's listed key. A body over 64 KiB answers 413. A paused workflow's call
/// answers `ignored` (`workflow_paused`). `flows.hooks.rotate` over REST answers no secret; the old
/// secret then fails and the new one, revealed once, starts a run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_call_starts_its_workflow_through_the_root_route() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, &unique("flows-webhook")).await;
    let created = create(
        &mut alice,
        &json!({
            "schema": "ever-flow/v1",
            "name": format!("On a call {}", ulid::Ulid::new()),
            "triggers": [{ "kind": "webhook", "filter": { "fields": ["ref"] } }],
            "steps": {
                "backup": { "kind": "backup", "on": { "resource": "res_e2eapp" }, "with": { "scope": "databases" } }
            }
        }),
    )
    .await;
    let id = created["workflow"]["id"].as_str().unwrap().to_owned();
    let hook = created["hooks"][0]["id"].as_str().unwrap().to_owned();
    let address = format!("/v1/hooks/flows/{hook}");
    assert_eq!(created["hooks"][0]["address"], json!(address), "{created}");
    let reveal = format!("/v1/flows/{id}/hooks/{hook}/secret");
    let (status, shown) = alice.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let secret = shown["secret"].as_str().unwrap().to_owned();

    let mut ci = app.client();
    let body = json!({ "ref": "main", "other": "dropped" });
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let ts = now.to_string();
    let (status, answer) = ci.call(Method::POST, &address, Some(body.clone())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    assert!(runs_of(&mut alice, &id).await.is_empty(), "nothing started");
    let signature = hook_signature(&secret, now, body.to_string().as_bytes());
    let (status, started) = ci
        .call_with(
            Method::POST,
            &address,
            Some(body.clone()),
            &[
                ("x-ever-timestamp", ts.as_str()),
                ("x-ever-signature-256", signature.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["result"], "run", "{started}");
    let runs = runs_of(&mut alice, &id).await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["id"], started["run"]);
    assert_eq!(
        runs[0]["trigger"]["fields"]["body"],
        json!({ "ref": "main" })
    );
    let view = drive(
        &app,
        &mut alice,
        runs[0]["id"].as_str().unwrap(),
        runs[0]["program"].as_str().unwrap(),
    )
    .await;
    assert_eq!(view["status"], "succeeded", "{view}");

    let large = json!({ "ref": "a".repeat(64 * 1024) });
    let (status, _) = ci.call(Method::POST, &address, Some(large)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "a body over 64 KiB");

    let (status, paused) = alice
        .call(Method::POST, &format!("/v1/flows/{id}/pause"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    let later = json!({ "ref": "later" });
    let signature = hook_signature(&secret, now, later.to_string().as_bytes());
    let (status, ignored) = ci
        .call_with(
            Method::POST,
            &address,
            Some(later),
            &[
                ("x-ever-timestamp", ts.as_str()),
                ("x-ever-signature-256", signature.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ignored}");
    assert_eq!(
        (&ignored["result"], &ignored["reason"]),
        (&json!("ignored"), &json!("workflow_paused")),
        "{ignored}"
    );
    let (status, resumed) = alice
        .call(Method::POST, &format!("/v1/flows/{id}/resume"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");

    let (status, rotated) = alice
        .call(
            Method::POST,
            &format!("/v1/flows/{id}/hooks/{hook}/rotate"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["reveal"], json!(reveal), "{rotated}");
    assert!(!rotated.to_string().contains("wfs_"), "{rotated}");
    let next = json!({ "ref": "next" });
    let signed_old = hook_signature(&secret, now, next.to_string().as_bytes());
    let (status, _) = ci
        .call_with(
            Method::POST,
            &address,
            Some(next.clone()),
            &[
                ("x-ever-timestamp", ts.as_str()),
                ("x-ever-signature-256", signed_old.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the old secret fails");
    let (status, shown) = alice.call(Method::POST, &reveal, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let new = shown["secret"].as_str().unwrap().to_owned();
    assert_ne!(new, secret);
    let signed_new = hook_signature(&new, now, next.to_string().as_bytes());
    let (status, started) = ci
        .call_with(
            Method::POST,
            &address,
            Some(next),
            &[
                ("x-ever-timestamp", ts.as_str()),
                ("x-ever-signature-256", signed_new.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["result"], "run", "{started}");
}

/// Runs the bucket programs of `workflows` until each has started a run or a minute has passed:
/// a bucket fires once its debounce has ended.
async fn fire_buckets(app: &App, client: &mut Client, workflows: &[String]) {
    let engine = app.jobs.programs.as_ref().expect("the program engine");
    let deadline = std::time::Instant::now() + super::GIVE_UP;
    loop {
        let mut waiting = false;
        for workflow in workflows {
            waiting |= runs_of(client, workflow).await.is_empty();
        }
        if !waiting || std::time::Instant::now() > deadline {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let programs: Vec<String> = sqlx::query_scalar(
            "SELECT program_id FROM p_flows.buckets
              WHERE workflow_id = ANY($1) AND program_id IS NOT NULL",
        )
        .bind(workflows)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        for program in programs {
            let id = ever_one_programs::ProgramId::parse(&program).expect("a program id");
            engine
                .run_program(&id)
                .await
                .expect("run the bucket's program");
        }
    }
}

/// Spec 082 plan §14, the H08 row: `sources` registers the triggers `push` and `tag`. A push to the
/// branch two bound resources follow appends one `source.changed` for each binding; through the
/// consumer and the workspace's inbox, a workflow on `push` to `main` starts one run for the commit
/// when its debounce ends, knowing the commit, the branch and one of the resources. Control: a
/// workflow on `push` to `release/*` starts nothing. `paths` reads the paths the push changed
/// (`changed_paths`), though the bindings watch every path: a push of `README.md` starts a workflow
/// on `*.md` and not one on `docs/**`; a push whose host capped its list counts as touching every
/// path, so it fires `docs/**` too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_to_two_bound_resources_starts_one_run_for_its_commit() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, &unique("flows-push")).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("push-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let con = super::sources::connect_fake(&mut alice).await;
    let repo = format!("pushed-{tag}");
    super::sources::create_fake_repo(&repo, &[("README.md", "x")]);
    let source = json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                         "ref": { "branch": "main" } });
    let mut resources = Vec::new();
    for name in ["api", "web"] {
        let (status, made) =
            super::sources::create_resource(&mut alice, &slug, name, source.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        resources.push(made["id"].as_str().unwrap().to_owned());
    }
    app.drain_consumers().await;
    let on_push = |filter: Value| {
        json!({
            "schema": "ever-flow/v1",
            "name": format!("On a push {}", ulid::Ulid::new()),
            "triggers": [{ "kind": "push", "filter": filter, "debounce": "2s" }],
            "steps": {
                "backup": { "kind": "backup", "on": { "resource": "res_e2eapp" }, "with": { "scope": "databases" } }
            }
        })
    };
    let mut saved = Vec::new();
    for filter in [
        json!({ "branch": "main" }),
        json!({ "branch": "release/*" }),
        json!({ "branch": "main", "paths": ["*.md"] }),
        json!({ "branch": "main", "paths": ["docs/**"] }),
    ] {
        saved.push(
            create(&mut alice, &on_push(filter)).await["workflow"]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let [workflow, elsewhere, markdown, docs] = <[String; 4]>::try_from(saved).unwrap();

    let head = super::sources::push(
        &mut alice,
        &repo,
        "main",
        json!({ "README.md": "y" }),
        "both",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    let changed: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM one_outbox WHERE event_type = 'source.changed' AND topic = $1
            AND data->>'commit' = $2
          ORDER BY created_at, id",
    )
    .bind(format!("sources:{ws}"))
    .bind(&head)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(changed.len(), 2, "one for each binding");
    for id in &changed {
        deliver_committed(&app, id).await;
    }
    // The commit's bucket fires once its debounce has ended.
    fire_buckets(&app, &mut alice, &[workflow.clone(), markdown.clone()]).await;
    let runs = runs_of(&mut alice, &workflow).await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["trigger"]["kind"], "push", "{runs:?}");
    let fields = &runs[0]["trigger"]["fields"];
    assert_eq!(fields["commit"], head.as_str(), "{fields}");
    assert_eq!(fields["branch"], "main", "{fields}");
    assert_eq!(fields["ref"], "refs/heads/main", "{fields}");
    assert!(
        resources.iter().any(|r| fields["resource"] == r.as_str()),
        "{fields}"
    );
    assert_eq!(
        runs_of(&mut alice, &elsewhere).await,
        [] as [serde_json::Value; 0]
    );
    let changed_paths: Vec<Value> =
        sqlx::query_scalar("SELECT data->'changed_paths' FROM one_outbox WHERE id = ANY($1)")
            .bind(&changed)
            .fetch_all(app.inspect())
            .await
            .unwrap();
    assert_eq!(
        changed_paths,
        [json!(["README.md"]), json!(["README.md"])],
        "though the bindings watch every path"
    );
    assert_eq!(runs_of(&mut alice, &markdown).await.len(), 1, "`*.md` fits");
    let buckets: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_flows.buckets WHERE workflow_id = $1")
            .bind(&docs)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(buckets, 0, "`docs/**` does not");
    assert_eq!(
        runs_of(&mut alice, &docs).await,
        [] as [serde_json::Value; 0]
    );

    // The host capped its list: every path.
    let capped = super::sources::push(
        &mut alice,
        &repo,
        "main",
        json!({ "README.md": "z" }),
        "capped",
        json!({ "truncate": true }),
    )
    .await;
    app.drain_consumers().await;
    let changed: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM one_outbox WHERE event_type = 'source.changed' AND topic = $1
            AND data->>'commit' = $2 AND data->'changed_paths' = 'null'::jsonb",
    )
    .bind(format!("sources:{ws}"))
    .bind(&capped)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(changed.len(), 2, "the paths are unknown");
    for id in &changed {
        deliver_committed(&app, id).await;
    }
    fire_buckets(&app, &mut alice, std::slice::from_ref(&docs)).await;
    let runs = runs_of(&mut alice, &docs).await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["trigger"]["fields"]["commit"], capped.as_str());
}
