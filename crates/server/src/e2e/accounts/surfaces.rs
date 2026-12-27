//! The surfaces agree (spec 081): one person connects the same account, plans its project and
//! applies the plan with the same value through REST, the CLI (`ever-one accounts connect`,
//! `accounts get`, `import project`) and MCP (`accounts__connect`, `accounts__get`,
//! `accounts__imports__plan`, `__apply`, `__get`), each in a team of its own with a full-role API
//! key. The deploy flow's two actions are the recording stand-ins of `imports.rs`, and its end is
//! announced as the deploy flow announces it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_plugin_account_fake::shared;
use serde_json::{Value, json};

use super::super::{App, Client, app_with, full_key, keyed, listening, switch_to, tool, unique};
use super::imports::{apply, import, item_id, plan, stand_in};
use super::{URL, fake_on, tables_holding};

/// The `small` account's project, as discovery keys it.
const PROJECT: &str = "app.project:prj-1";

/// `value` with what differs between teams by nature masked: ids (`<prefix>_<ULID>`, alone or as
/// a part of a path), times, idempotency keys, and a connection's `calls_this_hour` (the calls of
/// the clock hour it is read in: a read just after the hour turns says 0; the provider's calls are
/// compared on their own, [`provider_calls`]).
fn masked(value: &Value) -> Value {
    match value {
        Value::String(s) if is_time(s) => json!("<time>"),
        Value::String(s) => Value::String(
            s.split('/')
                .map(|part| if is_id(part) { "<id>" } else { part })
                .collect::<Vec<_>>()
                .join("/"),
        ),
        Value::Array(items) => Value::Array(items.iter().map(masked).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, v)| {
                    let v = match name.as_str() {
                        "idempotency_key" => json!("<key>"),
                        "calls_this_hour" => json!("<count>"),
                        _ => masked(v),
                    };
                    (name.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn is_id(text: &str) -> bool {
    text.split_once('_').is_some_and(|(prefix, rest)| {
        !prefix.is_empty()
            && prefix.bytes().all(|b| b.is_ascii_lowercase())
            && rest.len() == 26
            && ulid::Ulid::from_string(rest).is_ok()
    })
}

fn is_time(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 20 && b[..4].iter().all(u8::is_ascii_digit) && b[4] == b'-' && b[10] == b'T'
}

/// The three surfaces' answers are equal once masked.
fn same(what: &str, rest: &Value, cli: &Value, mcp: &Value) {
    let rest = masked(rest);
    assert_eq!(masked(cli), rest, "{what}: the CLI's and REST's differ");
    assert_eq!(masked(mcp), rest, "{what}: MCP's and REST's differ");
}

/// Runs `ever-one <words>` against `base` as the holder of `key`, with `stdin` piped; the exit
/// code, standard output and standard error.
async fn cli(base: &str, key: &str, words: &[&str], stdin: Option<&str>) -> (i32, String, String) {
    let platform = crate::deploy_flow_cli::Platform::new(base, key.to_owned()).unwrap();
    crate::accounts_cli::run_captured(&platform, words, stdin, Duration::from_millis(100)).await
}

/// [`cli`], while every flow an import of `ws` is applying through ends as succeeded (the create
/// is stood in: nothing else ends it).
async fn cli_settling(
    app: &App,
    ws: WorkspaceId,
    base: &str,
    key: &str,
    words: &[&str],
    stdin: Option<&str>,
) -> (i32, String, String) {
    let done = AtomicBool::new(false);
    let run = async {
        let out = cli(base, key, words, stdin).await;
        done.store(true, Ordering::SeqCst);
        out
    };
    let settle = async {
        while !done.load(Ordering::SeqCst) {
            let flows: Vec<String> = sqlx::query_scalar(
                "SELECT flow_id FROM p_accounts.imports
                  WHERE workspace_id = $1 AND state = 'applying' AND flow_id IS NOT NULL",
            )
            .bind(ws.to_string())
            .fetch_all(app.inspect())
            .await
            .unwrap();
            for flow in flows {
                succeeded(app, ws, &flow).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let (out, ()) = tokio::join!(run, settle);
    out
}

/// The deploy flow's `deploy-flow.succeeded` for `flow` of `ws`, handled by the imports' consumer.
async fn succeeded(app: &App, ws: WorkspaceId, flow: &str) {
    let event = ever_one_core::Event::new(
        ulid::Ulid::new(),
        0,
        format!("deploy-flow:{ws}"),
        "deploy-flow.succeeded",
        time::OffsetDateTime::now_utc(),
        json!({ "id": flow, "status": "succeeded", "at": "2026-11-22T00:00:00Z" }),
    );
    app.consumer("accounts.imports")
        .handle(&event)
        .await
        .unwrap();
}

/// An MCP session as the holder of `key`, initialized.
async fn mcp_session(app: &App, key: &str) -> Client {
    let mut mcp = keyed(app, key);
    let (status, init) = mcp
        .call(
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                         "params": { "protocolVersion": "2025-06-18", "capabilities": {},
                                     "clientInfo": { "name": "e2e", "version": "0" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{init}");
    mcp
}

/// The provider's calls for `ws`, in a stable order.
fn provider_calls(ws: WorkspaceId) -> Vec<String> {
    let mut calls: Vec<String> = shared()
        .calls(ws)
        .iter()
        .map(|c| serde_json::to_string(c).unwrap())
        .collect();
    calls.sort();
    calls
}

async fn connections(app: &App, ws: WorkspaceId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM p_accounts.connections WHERE workspace_id = $1")
        .bind(ws.to_string())
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// The same account connected, read back, its project planned, applied with the same value and
/// settled through REST, the CLI and MCP gives equal rows, ids and times aside: the connection, the
/// plan and the import; the deploy flow was asked the same by each, the value among it, and the
/// provider was read the same. The CLI reads the secret field and the value from standard input,
/// and refuses the field given as an argument before it sends anything, without repeating it.
/// Neither credential nor value is in a CLI output, an answer or a table (control: the outputs name
/// the connection).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_and_its_import_through_rest_the_cli_and_mcp_give_equal_rows() {
    let Some(app) = app_with(URL, fake_on()).await else {
        return;
    };
    let flow = stand_in(&app);
    let base = listening(&app).await;
    let value = format!("SENTINEL-H60-value-{}", ulid::Ulid::new());
    let mut alice = app.sign_in(&unique("acc-parity")).await;
    let mut teams = Vec::new();
    for surface in ["api", "cli", "mcp"] {
        let (status, team) = alice
            .call(
                Method::POST,
                "/v1/teams",
                Some(json!({ "name": format!("Accounts parity {surface}") })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{team}");
        let ws: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
        switch_to(&mut alice, ws).await;
        let key = full_key(&mut alice).await;
        let token = format!("SENTINEL-H60-{surface}-{}", ulid::Ulid::new());
        teams.push((ws, key, token));
    }
    let mut answers: Vec<Value> = Vec::new();
    let mut outputs: Vec<String> = Vec::new();

    // REST.
    let (ws, key, token) = &teams[0];
    let mut rest = keyed(&app, key);
    let (status, connected) = rest
        .call(
            Method::POST,
            "/v1/accounts",
            Some(json!({ "provider": "fake", "fields": { "account": "small", "token": token } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{connected}");
    let connection = connected["id"].as_str().unwrap().to_owned();
    let (status, rest_row) = rest
        .call(Method::GET, &format!("/v1/accounts/{connection}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{rest_row}");
    let item = item_id(&mut rest, &connection, PROJECT).await;
    let (status, rest_plan) = plan(&mut rest, json!({ "item": item })).await;
    assert_eq!(status, StatusCode::CREATED, "{rest_plan}");
    let id = rest_plan["import"].as_str().unwrap().to_owned();
    let (status, applied) = apply(
        &mut rest,
        &id,
        json!({ "plan_hash": rest_plan["plan_hash"], "values": { "DATABASE_URL": value } }),
        Some("parity-rest"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{applied}");
    succeeded(&app, *ws, applied["flow"].as_str().unwrap()).await;
    let rest_import = import(&mut rest, &id).await;
    answers.extend([connected, applied]);

    // The CLI. A secret field given as an argument is refused before anything is sent.
    let (ws, key, token) = &teams[1];
    let as_argument = format!("token={token}");
    let (code, out, err) = cli(
        &base,
        key,
        &[
            "accounts",
            "connect",
            "fake",
            "--field",
            "account=small",
            "--field",
            &as_argument,
        ],
        None,
    )
    .await;
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(err.contains("`token` is a secret"), "{err}");
    assert_eq!(connections(&app, *ws).await, 0, "nothing was sent");
    outputs.extend([out.clone(), err.clone()]);
    let (code, out, err) = cli(
        &base,
        key,
        &[
            "accounts",
            "connect",
            "fake",
            "--field",
            "account=small",
            "--field",
            "token=-",
            "--json",
        ],
        Some(token.as_str()),
    )
    .await;
    assert_eq!(code, 0, "{out}\n{err}");
    outputs.extend([out.clone(), err.clone()]);
    let connection = serde_json::from_str::<Value>(&out).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (code, out, err) = cli(&base, key, &["accounts", "get", &connection], None).await;
    assert_eq!(code, 0, "{out}\n{err}");
    outputs.extend([out.clone(), err.clone()]);
    let cli_row: Value = serde_json::from_str(&out).unwrap();
    let item = item_id(&mut keyed(&app, key), &connection, PROJECT).await;
    let (code, out, err) = cli(
        &base,
        key,
        &["import", "project", &item, "--plan", "--json"],
        None,
    )
    .await;
    assert_eq!(code, 0, "{out}\n{err}");
    outputs.extend([out.clone(), err.clone()]);
    let cli_plan: Value = serde_json::from_str(&out).unwrap();
    let id = cli_plan["import"].as_str().unwrap().to_owned();
    let (code, out, err) = cli_settling(
        &app,
        *ws,
        &base,
        key,
        &[
            "import",
            "project",
            &id,
            "--var",
            "DATABASE_URL=-",
            "--yes",
            "--json",
        ],
        Some(value.as_str()),
    )
    .await;
    assert_eq!(code, 0, "{out}\n{err}");
    outputs.extend([out.clone(), err.clone()]);
    let cli_import = serde_json::from_str::<Value>(&out).unwrap()["import"].clone();

    // MCP.
    let (ws, key, token) = &teams[2];
    let mut mcp = mcp_session(&app, key).await;
    let connected = tool(
        &mut mcp,
        2,
        "accounts__connect",
        json!({ "provider": "fake", "fields": { "account": "small", "token": token } }),
    )
    .await;
    let connection = connected["id"].as_str().unwrap().to_owned();
    let mcp_row = tool(
        &mut mcp,
        3,
        "accounts__get",
        json!({ "connection": connection }),
    )
    .await;
    let item = item_id(&mut keyed(&app, key), &connection, PROJECT).await;
    let mcp_plan = tool(
        &mut mcp,
        4,
        "accounts__imports__plan",
        json!({ "item": item }),
    )
    .await;
    let id = mcp_plan["import"].as_str().unwrap().to_owned();
    let applied = tool(
        &mut mcp,
        5,
        "accounts__imports__apply",
        json!({ "import": id, "plan_hash": mcp_plan["plan_hash"],
                "values": { "DATABASE_URL": value }, "idempotency_key": "parity-mcp" }),
    )
    .await;
    succeeded(&app, *ws, applied["flow"].as_str().unwrap()).await;
    let mcp_import = tool(
        &mut mcp,
        6,
        "accounts__imports__get",
        json!({ "import": id }),
    )
    .await;
    answers.extend([connected, applied]);

    // Equal rows, ids and times aside.
    same("the connection", &rest_row, &cli_row, &mcp_row);
    same("the plan", &rest_plan, &cli_plan, &mcp_plan);
    same("the import", &rest_import, &cli_import, &mcp_import);
    for (surface, view) in [
        ("api", &rest_import),
        ("cli", &cli_import),
        ("mcp", &mcp_import),
    ] {
        assert_eq!(view["state"], "applied", "{surface}: {view}");
    }
    // The deploy flow was asked the same, the value among it.
    let creates = flow.creates.lock().unwrap().clone();
    assert_eq!(creates.len(), 3, "one create per surface");
    assert!(
        masked(&creates[1]) == masked(&creates[0]) && masked(&creates[2]) == masked(&creates[0]),
        "the surfaces asked the deploy flow differently"
    );
    assert!(
        creates
            .iter()
            .all(|c| c["values"]["DATABASE_URL"] == value.as_str()),
        "control: the value reached the deploy flow from every surface"
    );
    // The provider was read the same.
    let rest_calls = provider_calls(teams[0].0);
    assert!(!rest_calls.is_empty(), "control: the provider was read");
    for (ws, _, _) in &teams[1..] {
        assert_eq!(provider_calls(*ws), rest_calls);
    }

    // Neither credential nor value in a CLI output, an answer or a table.
    let outputs = outputs.join("\n");
    answers.extend([
        rest_row,
        rest_plan,
        rest_import,
        cli_row,
        cli_plan,
        cli_import,
    ]);
    answers.extend([mcp_row, mcp_plan, mcp_import]);
    assert!(
        outputs.contains(&connection_of(&app, teams[1].0).await),
        "control: the outputs name the connection"
    );
    let mut needles: Vec<&str> = teams.iter().map(|(_, _, t)| t.as_str()).collect();
    needles.push(&value);
    for needle in needles {
        assert!(!outputs.contains(needle), "a CLI output held a secret");
        assert!(
            !answers.iter().any(|a| a.to_string().contains(needle)),
            "an answer held a secret"
        );
        assert_eq!(
            tables_holding(&app, needle).await,
            Vec::<String>::new(),
            "a table held a secret"
        );
    }
    for (ws, _, _) in &teams {
        shared().reset(*ws);
    }
}

/// The connection of `ws` (it has one).
async fn connection_of(app: &App, ws: WorkspaceId) -> String {
    sqlx::query_scalar("SELECT id FROM p_accounts.connections WHERE workspace_id = $1")
        .bind(ws.to_string())
        .fetch_one(app.inspect())
        .await
        .unwrap()
}
