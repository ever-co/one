//! The opt-in simulator on a fully assembled router. All credentials belong to fresh
//! test accounts. The same workspace journal serves REST, CLI actions and MCP.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app, app_with, keyed, personal_key, team_owner, tool};

const VMS: &str = "/v1/compute/rentals";
const QUOTE: &str = "/v1/compute/rentals/quote";
const APPROVALS: &str = "/v1/compute/rentals/approvals";
const USAGE: &str = "/v1/compute/rentals/usage";
const CREATE: &str = "/v1/actions/compute.rentals.create";

async fn simulator() -> Option<App> {
    app_with(
        "http://localhost:8970",
        json!({"compute":{"rental_simulation":true}}),
    )
    .await
}

async fn reviewed_simulator() -> Option<App> {
    app_with(
        "http://localhost:8970",
        json!({"compute":{"rental_simulation":true,"rental_agent_approval":true}}),
    )
    .await
}

fn vm(seconds: u32) -> Value {
    json!({"kind":"vm","size":"c4","region":"test-1","imageId":"linux-test","seconds":seconds})
}

async fn limited_simulator() -> Option<App> {
    app_with(
        "http://localhost:8970",
        json!({"compute":{"rental_simulation":true,"rental_agent_limits":{
            "per_order_nano_usd":1_800_000,"budget_nano_usd":2_000_000,
            "max_concurrent":2,"max_seconds":600
        }}}),
    )
    .await
}

fn confirm(quote: &Value, key: &str) -> Value {
    json!({"quoteId":quote["quoteId"],"requestKey":key,"maxNanoUsd":quote["totalNanoUsd"]})
}

async fn get(client: &mut Client, path: &str) -> Value {
    let (status, body) = client.call(Method::GET, path, None).await;
    assert_eq!(status, StatusCode::OK, "GET {path} {body}");
    body
}

/// Check the independently computed database amount against a public reading.
/// A pending placement has no runtime. An open hold includes accrued time.
async fn assert_reservation(app: &App, workspace: &str, q: &Value, lease: &Value, phase: &str) {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM p_compute.rental_reservations r
         WHERE workspace_id=$1 AND (operation_id=$2 OR quote_id=$3)",
    )
    .bind(workspace)
    .bind(lease["operationId"].as_str().unwrap())
    .bind(q["quoteId"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["operation_id"], lease["operationId"]);
    assert_eq!(row["resource_id"], lease["id"]);
    assert_eq!(row["quote_id"], q["quoteId"]);
    assert_eq!(row["rate_version"], q["rateVersion"]);
    assert_eq!(row["duration_seconds"], lease["seconds"]);
    assert_eq!(row["phase"], phase);
    let maximum = q["totalNanoUsd"].as_str().unwrap().parse::<u64>().unwrap();
    let amount = |field: &str| lease[field].as_str().unwrap().parse::<u64>().unwrap();
    let committed = amount("heldNanoUsd") + amount("accruedNanoUsd");
    assert_eq!(row["maximum_nano_usd"], maximum);
    assert_eq!(row["committed_nano_usd"], committed);
    assert_eq!(maximum - committed, amount("releasedNanoUsd"));
    if matches!(phase, "delivered" | "reserved") {
        assert!(row["billed_seconds"].is_null());
    } else {
        assert_eq!(row["billed_seconds"], lease["billedSeconds"]);
        assert_eq!(amount("heldNanoUsd"), 0);
    }
}

async fn post(client: &mut Client, path: &str, input: Value, expected: StatusCode) -> Value {
    let (status, body) = client.call(Method::POST, path, Some(input)).await;
    assert_eq!(status, expected, "POST {path} {body}");
    body
}

async fn tools(client: &mut Client) -> Value {
    let reply = post(
        client,
        "/mcp",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        StatusCode::OK,
    )
    .await;
    reply["result"]["tools"].clone()
}

async fn assert_mcp_denied(client: &mut Client, name: &str, arguments: Value) {
    let reply = post(
        client,
        "/mcp",
        json!({
            "jsonrpc":"2.0","id":9,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}
        }),
        StatusCode::OK,
    )
    .await;
    assert_eq!(reply["result"]["isError"], true, "{name}: {reply}");
}

async fn assert_mcp_review_guard(client: &mut Client, quote: &Value, is_key: bool) {
    let list = tools(client).await;
    assert!(named(&list, "compute__rentals__catalog").is_some());
    for name in [
        "compute__rentals__quote",
        "compute__rentals__quote_status",
        "compute__rentals__request_approval",
        "compute__rentals__create",
        "compute__rentals__start",
        "compute__runners__create",
        "compute__snapshots__create",
        "compute__snapshots__restore",
    ] {
        assert_eq!(named(&list, name).is_some(), is_key, "{name}");
    }
    let approve =
        json!({"id":quote["quoteId"],"decision":"approve","maxNanoUsd":quote["totalNanoUsd"]});
    for (name, args) in [
        ("compute__rentals__approvals", json!({})),
        ("compute__rentals__decide_approval", approve),
    ] {
        assert!(named(&list, name).is_none(), "{name}");
        assert_mcp_denied(client, name, args).await;
    }
}

fn named<'a>(list: &'a Value, name: &str) -> Option<&'a Value> {
    list.as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == name)
}

/// Reconcile the interval details and totals from one response, even as the clock advances.
fn assert_usage(report: &Value, intervals: usize) {
    const NANOS_PER_CENT: u64 = 10_000_000;
    let amount = |entry: &Value, key: &str| entry[key].as_str().unwrap().parse::<u64>().unwrap();
    assert_eq!(report["mode"], "simulation");
    assert_eq!(report["currency"], "USD");
    assert!(report["asOf"].is_string());
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), intervals);
    for key in ["heldNanoUsd", "accruedNanoUsd"] {
        let total = items.iter().map(|item| amount(item, key)).sum::<u64>();
        assert_eq!(amount(report, key), total);
    }
    let accrued = amount(report, "accruedNanoUsd");
    let mut total = 0;
    for period in report["periods"].as_array().unwrap().iter().rev() {
        let products = ["vmNanoUsd", "runnerNanoUsd", "snapshotNanoUsd"]
            .iter()
            .map(|key| amount(period, key))
            .sum::<u64>();
        assert_eq!(amount(period, "accruedNanoUsd"), products);
        assert_eq!(
            amount(period, "openingRemainderNanoUsd"),
            total % NANOS_PER_CENT
        );
        let cents = total / NANOS_PER_CENT;
        total += products;
        assert_eq!(amount(period, "wholeCents"), total / NANOS_PER_CENT - cents);
        assert_eq!(amount(period, "remainderNanoUsd"), total % NANOS_PER_CENT);
    }
    assert_eq!(total, accrued);
    assert_eq!(
        accrued + amount(report, "heldNanoUsd") + amount(report, "availableNanoUsd"),
        amount(report, "limitNanoUsd")
    );
    assert_eq!(amount(report, "wholeCents"), accrued / NANOS_PER_CENT);
    assert_eq!(amount(report, "remainderNanoUsd"), accrued % NANOS_PER_CENT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_installation_advertises_only_the_disabled_catalog() {
    let Some(app) = app().await else { return };
    let (mut owner, workspace, _) = team_owner(&app, "rental-off").await;
    let catalog = get(&mut owner, "/v1/compute/rentals/catalog").await;
    assert_eq!(catalog["enabled"], false);
    assert_eq!(catalog["sizes"], json!([]));
    let list = tools(&mut owner).await;
    assert!(named(&list, "compute__rentals__catalog").is_some());
    for name in [
        "compute__rentals__quote",
        "compute__rentals__request_approval",
        "compute__rentals__quote_status",
        "compute__rentals__approvals",
        "compute__rentals__decide_approval",
        "compute__rentals__usage",
        "compute__rentals__create",
        "compute__runners__create",
        "compute__snapshots__create",
    ] {
        assert!(named(&list, name).is_none(), "{name}");
    }
    let (status, _) = owner.call(Method::GET, USAGE, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    post(&mut owner, QUOTE, vm(1), StatusCode::NOT_FOUND).await;
    post(
        &mut owner,
        CREATE,
        json!({"input":{}}),
        StatusCode::NOT_FOUND,
    )
    .await;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.rental_simulations WHERE workspace_id=$1",
    )
    .bind(workspace)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(count, 0);
}

/// A read-only API key may estimate but cannot accept a quote. Even a manager cannot
/// consume a quote bound to a different credential of the same account.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_quote_is_non_binding_and_scoped_to_its_caller() {
    let Some(app) = simulator().await else { return };
    let (mut owner, workspace, _) = team_owner(&app, "rental-read").await;
    let key = personal_key(&mut owner, json!(["compute:read"])).await;
    let mut reader = keyed(&app, &key);
    let list = tools(&mut reader).await;
    let estimate = named(&list, "compute__rentals__quote").unwrap();
    assert_eq!(estimate["annotations"]["readOnlyHint"], false);
    assert_eq!(estimate["annotations"]["destructiveHint"], false);
    let status = named(&list, "compute__rentals__quote_status").unwrap();
    assert_eq!(status["annotations"]["readOnlyHint"], true);
    assert!(named(&list, "compute__rentals__request_approval").is_none());
    assert!(named(&list, "compute__rentals__create").is_none());
    let actions = get(&mut reader, "/v1/actions").await;
    assert!(named(&actions, "compute.rentals.quote").is_some());
    assert!(named(&actions, "compute.rentals.usage").is_some());
    assert!(named(&actions, "compute.rentals.create").is_none());

    let q = tool(&mut reader, 2, "compute__rentals__quote", vm(1)).await;
    assert_eq!(q["mode"], "simulation");
    assert_eq!(q["currency"], "USD");
    assert_eq!(q["totalNanoUsd"], "3000");
    assert_eq!(q["autoRenew"], false);
    assert!(q["expiresAt"].is_string());
    let path = format!("{VMS}/quotes/{}", q["quoteId"].as_str().unwrap());
    assert_eq!(get(&mut reader, &path).await["quoteId"], q["quoteId"]);
    post(
        &mut reader,
        &format!("{path}/request"),
        json!({}),
        StatusCode::FORBIDDEN,
    )
    .await;
    let usage = tool(&mut reader, 4, "compute__rentals__usage", json!({})).await;
    assert_usage(&usage, 0);
    let order = confirm(&q, "reader-01");
    post(&mut reader, VMS, order.clone(), StatusCode::FORBIDDEN).await;
    post(
        &mut reader,
        CREATE,
        json!({"input":order}),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_mcp_denied(&mut reader, "compute__rentals__create", order.clone()).await;
    post(&mut owner, VMS, order, StatusCode::NOT_FOUND).await;

    for (field, value) in [
        ("currency", "EUR"),
        ("workspace", workspace.as_str()),
        ("taxNanoUsd", "0"),
        ("clock", "now"),
        ("region", "unknown"),
        ("sourceId", "other"),
    ] {
        let mut bad = vm(1);
        bad[field] = json!(value);
        post(&mut reader, QUOTE, bad, StatusCode::BAD_REQUEST).await;
    }
    assert_eq!(get(&mut owner, VMS).await["items"], json!([]));
}

/// An unrestricted legacy key can still stop a VM. It cannot inherit spending
/// from the owner, even by bypassing discovery and calling the action directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strict_orders_require_explicit_scopes_on_every_surface() {
    let Some(app) = limited_simulator().await else {
        return;
    };
    let (mut owner, _, _) = team_owner(&app, "rental-scope").await;
    for scopes in [
        json!([]),
        json!(["compute:read", "compute:manage"]),
        json!(["compute:read", "compute:spend"]),
    ] {
        let can_stop = scopes.as_array().unwrap().is_empty()
            || scopes
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "compute:manage");
        let key = personal_key(&mut owner, scopes).await;
        let mut agent = keyed(&app, &key);
        let list = tools(&mut agent).await;
        assert!(named(&list, "compute__rentals__quote").is_some());
        assert_eq!(named(&list, "compute__rentals__stop").is_some(), can_stop);
        for action in [
            "rentals__create",
            "rentals__start",
            "rentals__request_approval",
            "runners__create",
            "snapshots__create",
            "snapshots__restore",
        ] {
            assert!(named(&list, &format!("compute__{action}")).is_none());
        }
        let actions = get(&mut agent, "/v1/actions").await;
        assert!(named(&actions, "compute.rentals.create").is_none());
        let q = post(&mut agent, QUOTE, vm(1), StatusCode::OK).await;
        let order = confirm(&q, "not-allowed");
        post(&mut agent, VMS, order.clone(), StatusCode::FORBIDDEN).await;
        post(
            &mut agent,
            CREATE,
            json!({"input":order}),
            StatusCode::FORBIDDEN,
        )
        .await;
        assert_mcp_denied(&mut agent, "compute__rentals__create", order).await;
        assert_mcp_denied(
            &mut agent,
            "compute__rentals__request_approval",
            json!({"id":q["quoteId"]}),
        )
        .await;
    }
    assert_eq!(get(&mut owner, APPROVALS).await["items"], json!([]));
    assert_usage(&get(&mut owner, USAGE).await, 0);
}

async fn authorize_order(owner: &mut Client, agent: &mut Client, request: &str) -> Value {
    let q = tool(agent, 1, "compute__rentals__quote", vm(600)).await;
    assert_eq!(q["agentLimits"]["budgetNanoUsd"], "2000000");
    let id = q["quoteId"].as_str().unwrap();
    let pending = tool(
        agent,
        2,
        "compute__rentals__request_approval",
        json!({"id":id}),
    )
    .await;
    assert_eq!(pending["approval"], "pending");
    post(
        owner,
        &format!("{VMS}/quotes/{id}/decide"),
        json!({"decision":"approve","maxNanoUsd":q["totalNanoUsd"]}),
        StatusCode::OK,
    )
    .await;
    confirm(&q, request)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_keys_cannot_reserve_more_than_their_shared_agent_budget() {
    let Some(app) = limited_simulator().await else {
        return;
    };
    let (mut owner, _, _) = team_owner(&app, "rental-grant").await;
    let scopes = json!(["compute:read", "compute:manage", "compute:spend"]);
    let mut a = keyed(&app, &personal_key(&mut owner, scopes.clone()).await);
    let mut b = keyed(&app, &personal_key(&mut owner, scopes).await);
    let actions = get(&mut a, "/v1/actions").await;
    let info = named(&actions, "compute.rentals.create").unwrap();
    assert_eq!(info["permission"], "compute:spend");
    assert_eq!(info["additional_permissions"], json!(["compute:manage"]));
    assert_eq!(info["explicit_key_scopes"], true);
    assert!(named(&actions, "compute.rentals.decide_approval").is_none());
    let one = authorize_order(&mut owner, &mut a, "reserve-first").await;
    let two = authorize_order(&mut owner, &mut b, "reserve-second").await;
    let (left, right) = tokio::join!(
        a.call(Method::POST, VMS, Some(one.clone())),
        b.call(Method::POST, CREATE, Some(json!({"input":two})))
    );
    let (winner, request, receipt) = match (left.0, right.0) {
        (StatusCode::OK, StatusCode::CONFLICT) => (&mut a, one, left.1),
        (StatusCode::CONFLICT, StatusCode::OK) => (&mut b, two, right.1),
        pair => panic!("expected one reservation and one budget refusal: {pair:?}"),
    };
    let replay = tool(winner, 3, "compute__rentals__create", request).await;
    assert_eq!(receipt, replay);
    assert_usage(&get(&mut owner, USAGE).await, 1);
    let stop = format!("{VMS}/{}/stop", receipt["id"].as_str().unwrap());
    let mut manager = keyed(
        &app,
        &personal_key(&mut owner, json!(["compute:manage"])).await,
    );
    let stopped = post(
        &mut manager,
        &stop,
        json!({"requestKey":"safe-stop"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(stopped["heldNanoUsd"], "0");
}

/// A manager's API key can request review but cannot exercise the manager's session
/// authority. Approval alone never reserves simulated credit or creates a machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automated_quote_requires_a_manager_session_and_the_original_key() {
    let Some(app) = reviewed_simulator().await else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "rental-review").await;
    let key = personal_key(&mut owner, json!(["compute:read", "compute:manage"])).await;
    let mut agent = keyed(&app, &key);
    let catalog = get(&mut agent, "/v1/compute/rentals/catalog").await;
    assert_eq!(catalog["agentApprovalRequired"], true);
    let q = tool(&mut agent, 1, "compute__rentals__quote", vm(600)).await;
    assert_eq!(q["approval"], "required");
    let id = q["quoteId"].as_str().unwrap();
    let path = format!("{VMS}/quotes/{id}");
    let decide = format!("{path}/decide");
    let accept = json!({"decision":"approve","maxNanoUsd":q["totalNanoUsd"]});
    let order = confirm(&q, "approval-01");
    post(&mut agent, VMS, order.clone(), StatusCode::FORBIDDEN).await;
    post(&mut owner, &decide, accept.clone(), StatusCode::NOT_FOUND).await;

    let pending = tool(
        &mut agent,
        2,
        "compute__rentals__request_approval",
        json!({"id":id}),
    )
    .await;
    assert_eq!(pending["approval"], "pending");
    assert_eq!(pending["expiresAt"], q["expiresAt"]);
    assert_mcp_review_guard(&mut agent, &q, true).await;
    assert_mcp_review_guard(&mut owner, &q, false).await;
    assert_eq!(get(&mut agent, &path).await, pending);
    let (status, _) = owner.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = agent.call(Method::GET, APPROVALS, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    post(&mut agent, &decide, accept.clone(), StatusCode::FORBIDDEN).await;
    post(
        &mut agent,
        CREATE,
        json!({"input":order}),
        StatusCode::FORBIDDEN,
    )
    .await;
    let reviews = get(&mut owner, APPROVALS).await;
    assert_eq!(reviews["mode"], "simulation");
    assert_eq!(reviews["items"], json!([pending]));
    post(
        &mut owner,
        &decide,
        json!({"decision":"approve","maxNanoUsd":"1"}),
        StatusCode::CONFLICT,
    )
    .await;
    let approved = post(&mut owner, &decide, accept.clone(), StatusCode::OK).await;
    assert_eq!(approved["approval"], "approved");
    assert_eq!(
        post(&mut owner, &decide, accept, StatusCode::OK).await,
        approved
    );
    let status = tool(
        &mut agent,
        3,
        "compute__rentals__quote_status",
        json!({"id":id}),
    )
    .await;
    assert_eq!(status, approved);
    post(&mut owner, VMS, order.clone(), StatusCode::NOT_FOUND).await;
    assert_usage(&get(&mut agent, USAGE).await, 0);
    let guest = tool(&mut agent, 4, "compute__rentals__create", order).await;
    assert_eq!(guest["state"], "ready");
    assert_eq!(guest["heldNanoUsd"], q["totalNanoUsd"]);
    let audit: Vec<(String, String)> = sqlx::query_as(
        "SELECT actor->>'kind',data->>'approval' FROM one_audit
           WHERE workspace_id=$1 AND action='compute.rental_approval' AND target=$2
           ORDER BY data->>'approval'",
    )
    .bind(workspace)
    .bind(format!("simulation:{id}"))
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        audit,
        vec![
            ("account".to_owned(), "approved".to_owned()),
            ("api_key".to_owned(), "pending".to_owned())
        ]
    );
}

/// A session can place a human order directly, but MCP cannot borrow that session
/// to issue a quote or accept even a valid quote placed in the console.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_cannot_bypass_agent_review_by_using_a_browser_session() {
    let Some(app) = reviewed_simulator().await else {
        return;
    };
    let (mut owner, _, _) = team_owner(&app, "rental-session").await;
    assert_mcp_denied(&mut owner, "compute__rentals__quote", vm(600)).await;
    let quote = post(&mut owner, QUOTE, vm(600), StatusCode::OK).await;
    let order = confirm(&quote, "console-01");
    assert_mcp_denied(&mut owner, "compute__rentals__create", order.clone()).await;
    assert_usage(&get(&mut owner, USAGE).await, 0);
    let guest = post(&mut owner, VMS, order, StatusCode::OK).await;
    assert_eq!(guest["state"], "ready");
}

/// A rejected order cannot be resubmitted for approval or accepted through another client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_automated_quote_stays_rejected_on_retry() {
    let Some(app) = reviewed_simulator().await else {
        return;
    };
    let (mut owner, _, _) = team_owner(&app, "rental-reject").await;
    let (mut outsider, _, _) = team_owner(&app, "rental-isolated").await;
    let key = personal_key(&mut owner, json!(["compute:read", "compute:manage"])).await;
    let mut agent = keyed(&app, &key);
    let q = post(&mut agent, QUOTE, vm(600), StatusCode::OK).await;
    let id = q["quoteId"].as_str().unwrap();
    let request = format!("{VMS}/quotes/{id}/request");
    let decide = format!("{VMS}/quotes/{id}/decide");
    let reject = json!({"decision":"reject","maxNanoUsd":q["totalNanoUsd"]});
    let pending = post(&mut agent, &request, json!({}), StatusCode::OK).await;
    assert_eq!(pending["approval"], "pending");
    assert_eq!(get(&mut outsider, APPROVALS).await["items"], json!([]));
    post(
        &mut outsider,
        &decide,
        reject.clone(),
        StatusCode::NOT_FOUND,
    )
    .await;
    let rejected = post(&mut owner, &decide, reject, StatusCode::OK).await;
    assert_eq!(rejected["approval"], "rejected");
    post(
        &mut owner,
        &decide,
        json!({"decision":"approve","maxNanoUsd":q["totalNanoUsd"]}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        post(&mut agent, &request, json!({}), StatusCode::OK).await,
        rejected
    );
    post(
        &mut agent,
        CREATE,
        json!({"input":confirm(&q,"reject-01")}),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_usage(&get(&mut agent, USAGE).await, 0);
}

/// A request can be authenticated before a pause and only obtain the workspace
/// lock after it. Wait for a PostgreSQL lock edge instead of guessing a delay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_while_waiting_for_the_journal_prevents_review_and_commit() {
    use std::time::Duration;

    let Some(app) = limited_simulator().await else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "rental-wait").await;
    for commit in [false, true] {
        let (status, issued) = owner.call(Method::POST, "/v1/account/api-keys",
            Some(json!({"name":"rental-wait","scopes":["compute:read","compute:manage","compute:spend"]}))).await;
        assert_eq!(status, StatusCode::CREATED);
        let mut agent = keyed(&app, issued["key"].as_str().unwrap());
        let id = issued["id"].as_str().unwrap();
        let (path, body) = if commit {
            (
                VMS.to_string(),
                authorize_order(&mut owner, &mut agent, "paused-writer").await,
            )
        } else {
            let q = post(&mut agent, QUOTE, vm(600), StatusCode::OK).await;
            (
                format!("{VMS}/quotes/{}/request", q["quoteId"].as_str().unwrap()),
                json!({}),
            )
        };
        let mut lock = app.inspect().begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar(
            "SELECT pg_backend_pid() FROM p_compute.rental_simulations WHERE workspace_id=$1 FOR UPDATE")
            .bind(&workspace).fetch_one(&mut *lock).await.unwrap();
        let pause = async {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))")
                        .bind(pid).fetch_one(app.inspect()).await.unwrap();
                    if waiting { break; }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.expect("request never reached the journal lock");
            let (status, _) = owner
                .call(
                    Method::POST,
                    &format!("/v1/account/api-keys/{id}:pause"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            lock.commit().await.unwrap();
        };
        let ((status, _), ()) = tokio::join!(agent.call(Method::POST, &path, Some(body)), pause);
        assert_eq!(status, StatusCode::FORBIDDEN);
        if !commit {
            assert_eq!(get(&mut owner, APPROVALS).await["items"], json!([]));
        }
        assert_usage(&get(&mut owner, USAGE).await, 0);
    }
}

/// A quote must not outlive the caller's authority to accept it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_a_manager_key_after_a_quote_prevents_commit() {
    let Some(app) = simulator().await else { return };
    let (mut owner, _, _) = team_owner(&app, "rental-pause").await;
    let (status, issued) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({"name":"rental-preview","scopes":["compute:read","compute:manage"]})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut agent = keyed(&app, issued["key"].as_str().unwrap());
    let id = issued["id"].as_str().unwrap();
    let q = tool(&mut agent, 1, "compute__rentals__quote", vm(600)).await;
    let (status, _) = owner
        .call(
            Method::POST,
            &format!("/v1/account/api-keys/{id}:pause"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let refused = post(
        &mut agent,
        CREATE,
        json!({"input":confirm(&q,"paused-01")}),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert!(refused.to_string().contains("key_paused"));
    assert_eq!(get(&mut owner, VMS).await["items"], json!([]));
}

/// Replay a commitment, deliver its scheduled job twice and lose the acknowledgement.
/// There must still be exactly one pair of interval events on the team's topic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_worker_replays_without_double_reporting_or_extending_usage() {
    use ever_one_plugin_api::JobOutcome;

    let Some(app) = simulator().await else { return };
    let (mut owner, workspace, _) = team_owner(&app, "rental-deadline").await;
    let q = post(&mut owner, QUOTE, vm(1), StatusCode::OK).await;
    let input = confirm(&q, "expiry-replay");
    let lease = post(&mut owner, VMS, input.clone(), StatusCode::OK).await;
    assert_eq!(post(&mut owner, VMS, input, StatusCode::OK).await, lease);
    let operation = lease["operationId"].as_str().unwrap();
    let job = "compute.finish_simulation";
    let jobs: Vec<(Value, bool)> = sqlx::query_as(
        "SELECT payload, run_at = ($3::text)::timestamptz FROM one_job
         WHERE kind=$1 AND payload->>'operation'=$2",
    )
    .bind(job)
    .bind(operation)
    .bind(lease["deadline"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let payload = json!({"workspace":workspace,"operation":operation});
    assert_eq!(jobs, vec![(payload.clone(), true)]);

    let finish = app.jobs.handler(job).unwrap();
    assert!(matches!(finish.run(json!({})).await, JobOutcome::Park(_)));
    // A one-second expiry must already be reflected before any worker runs.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let before = get(&mut owner, USAGE).await;
    assert_eq!(before["accruedNanoUsd"], "3000");
    assert_eq!(before["heldNanoUsd"], "0");
    assert_reservation(&app, &workspace, &q, &before["items"][0], "delivered").await;
    let before_events: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox WHERE topic=$1 AND data->>'operationId'=$2",
    )
    .bind(format!("compute:{workspace}"))
    .bind(operation)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(before_events, ["compute.simulation_opened"]);
    let (a, b) = tokio::join!(finish.run(payload.clone()), finish.run(payload.clone()));
    assert!(matches!(a, JobOutcome::Done));
    assert!(matches!(b, JobOutcome::Done));
    assert!(matches!(finish.run(payload).await, JobOutcome::Done));
    let after = get(&mut owner, USAGE).await;
    assert_eq!(after["items"], before["items"]);
    assert_eq!(after["periods"], before["periods"]);
    assert_reservation(&app, &workspace, &q, &after["items"][0], "settled").await;

    let events: Vec<(String, Value)> = sqlx::query_as(
        "SELECT event_type,data FROM one_outbox
         WHERE topic=$1 AND data->>'operationId'=$2 ORDER BY seq",
    )
    .bind(format!("compute:{workspace}"))
    .bind(operation)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, "compute.simulation_opened");
    assert_eq!(events[0].1["heldNanoUsd"], "3000");
    assert_eq!(events[1].0, "compute.simulation_closed");
    assert_eq!(events[1].1["at"], lease["deadline"]);
    assert_eq!(events[1].1["accruedNanoUsd"], "3000");
    assert_eq!(events[1].1["releasedNanoUsd"], "0");
    assert_eq!(events[1].1["billedSeconds"], 1);
    assert_eq!(events[1].1["heldNanoUsd"], "0");
}

/// Race the same creation over MCP and the action API. Track one VM through a stop
/// and restart, checking the two intervals and the absence of real fleet enrollment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_commit_replays_across_clients_and_stays_inside_the_team() {
    let Some(app) = simulator().await else { return };
    let (mut owner, workspace, _) = team_owner(&app, "rental-shared").await;
    let (mut outsider, _, _) = team_owner(&app, "rental-other").await;
    let key = personal_key(&mut owner, json!(["compute:read", "compute:manage"])).await;
    let mut agent = keyed(&app, &key);
    let list = tools(&mut agent).await;
    let create = named(&list, "compute__rentals__create").unwrap();
    assert_eq!(create["annotations"]["destructiveHint"], true);
    let q = tool(&mut agent, 2, "compute__rentals__quote", vm(600)).await;
    let order = confirm(&q, "shared-01");
    post(&mut outsider, VMS, order.clone(), StatusCode::NOT_FOUND).await;
    let mut below = order.clone();
    let total = q["totalNanoUsd"].as_str().unwrap().parse::<u64>().unwrap();
    below["maxNanoUsd"] = json!((total - 1).to_string());
    post(&mut agent, VMS, below, StatusCode::BAD_REQUEST).await;
    assert_eq!(get(&mut owner, VMS).await["items"], json!([]));
    let mut twin = agent.twin();
    let (created, other) = tokio::join!(
        tool(&mut agent, 3, "compute__rentals__create", order.clone()),
        post(&mut twin, CREATE, json!({"input":order}), StatusCode::OK)
    );
    assert_eq!(created, other);
    assert_eq!(created["state"], "ready");
    assert_eq!(created["heldNanoUsd"], q["totalNanoUsd"]);
    let id = created["id"].as_str().unwrap();
    let path = format!("{VMS}/{id}");
    assert_eq!(
        post(&mut agent, VMS, order.clone(), StatusCode::OK).await,
        created
    );

    let mut changed = order;
    changed["maxNanoUsd"] = json!("2000000");
    post(&mut agent, VMS, changed, StatusCode::CONFLICT).await;
    post(
        &mut agent,
        VMS,
        confirm(&q, "different-key"),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(
        get(&mut owner, VMS).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(get(&mut outsider, VMS).await["items"], json!([]));
    let (status, _) = outsider.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let stop = json!({"requestKey":"stop-once"});
    let stop_path = format!("{path}/stop");
    post(
        &mut outsider,
        &stop_path,
        stop.clone(),
        StatusCode::NOT_FOUND,
    )
    .await;
    post(
        &mut owner,
        &stop_path,
        json!({"id":id,"requestKey":"stop-once"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let ended = post(&mut owner, &stop_path, stop, StatusCode::OK).await;
    assert_eq!(ended["operationId"], created["operationId"]);
    assert_eq!(ended["state"], "stopped");
    assert_eq!(ended["heldNanoUsd"], "0");
    let amount = |field: &str| ended[field].as_str().unwrap().parse::<u64>().unwrap();
    assert_eq!(amount("accruedNanoUsd") + amount("releasedNanoUsd"), total);
    let replay = tool(
        &mut owner,
        4,
        "compute__rentals__stop",
        json!({"id":id,"requestKey":"stop-once"}),
    )
    .await;
    assert_eq!(replay, ended);
    let closed: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE topic=$1 AND event_type='compute.simulation_closed'
         AND data->>'operationId'=$2",
    )
    .bind(format!("compute:{workspace}"))
    .bind(created["operationId"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["at"], ended["endedAt"]);
    assert_eq!(closed[0]["releasedNanoUsd"], ended["releasedNanoUsd"]);
    let inspect = post(
        &mut agent,
        "/v1/actions/compute.rentals.get",
        json!({"input":{"id":id}}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(inspect, ended);
    let restarted = post(
        &mut owner,
        QUOTE,
        json!({"kind":"vm","size":"c4","seconds":600,"region":"test-1",
            "operation":"start","sourceId":id}),
        StatusCode::OK,
    )
    .await;
    let accept = confirm(&restarted, "restart-01");
    let running = tool(&mut owner, 5, "compute__rentals__start", accept.clone()).await;
    assert_eq!(running["id"], id);
    assert_ne!(running["operationId"], created["operationId"]);
    assert_eq!(running["state"], "ready");
    assert_reservation(&app, &workspace, &q, &ended, "settled").await;
    assert_reservation(&app, &workspace, &restarted, &running, "delivered").await;
    assert_eq!(
        post(&mut owner, &format!("{path}/start"), accept, StatusCode::OK).await,
        running
    );
    // A replay of the previous interval's stop must not end the new interval.
    let previous = post(
        &mut owner,
        &stop_path,
        json!({"requestKey":"stop-once"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(previous, ended);
    assert_eq!(get(&mut owner, &path).await["state"], "ready");
    let usage = get(&mut agent, USAGE).await;
    assert_usage(&usage, 2);
    assert_eq!(usage["items"][0]["operationId"], running["operationId"]);
    assert_eq!(usage["items"][1], ended);
    assert_usage(&get(&mut outsider, USAGE).await, 0);

    let log: Vec<(String, Value)> = sqlx::query_as(
        "SELECT actor->>'kind',data FROM one_audit
           WHERE workspace_id=$1 AND action='compute.rental_simulated' AND target=$2
           ORDER BY data->>'action'",
    )
    .bind(&workspace)
    .bind(format!("simulation:{id}"))
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(log.len(), 3, "one creation, one restart and one stop");
    assert_eq!(log[0].0, "api_key");
    assert_eq!(log[0].1["action"], "compute.rentals.create");
    assert_eq!(log[0].1["operationId"], created["operationId"]);
    assert_eq!(log[1].0, "account");
    assert_eq!(log[1].1["action"], "compute.rentals.start");
    assert_eq!(log[1].1["operationId"], running["operationId"]);
    assert_eq!(log[2].0, "account");
    assert_eq!(log[2].1["action"], "compute.rentals.stop");
    assert_eq!(log[2].1["operationId"], created["operationId"]);
    let servers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_compute.servers WHERE workspace_id=$1")
            .bind(&workspace)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(servers, 0);
    #[cfg(feature = "plugin-billing")]
    {
        let billed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_billing.usage WHERE workspace_id=$1 AND meter LIKE 'compute.%'",
        )
        .bind(&workspace)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert_eq!(
            billed, 0,
            "a simulation must not generate real compute usage"
        );
    }
}

/// Each 31-day c32 order fits the simulation limit alone. Together they exceed it.
/// Two clients must not both see a free budget, even with separate quotes and keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_reservations_cannot_exceed_simulated_credit() {
    let Some(app) = simulator().await else { return };
    let (mut owner, workspace, _) = team_owner(&app, "rental-cap").await;
    let mut intent = vm(2_678_400);
    intent["size"] = json!("c32");
    let first = post(&mut owner, QUOTE, intent.clone(), StatusCode::OK).await;
    let second = post(&mut owner, QUOTE, intent, StatusCode::OK).await;
    let a = confirm(&first, "reserve-a");
    let b = confirm(&second, "reserve-b");
    let mut twin = owner.twin();
    let ((sa, ra), (sb, rb)) = tokio::join!(
        owner.call(Method::POST, VMS, Some(a.clone())),
        twin.call(Method::POST, VMS, Some(b.clone()))
    );
    let (accepted, retry) = match (sa, sb) {
        (StatusCode::OK, StatusCode::CONFLICT) => (ra, b),
        (StatusCode::CONFLICT, StatusCode::OK) => (rb, a),
        _ => panic!("expected one reservation and one refusal, got {sa} {ra} and {sb} {rb}"),
    };
    assert_eq!(
        get(&mut owner, VMS).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let id = accepted["id"].as_str().unwrap();
    let (won, lost) = if sa == StatusCode::OK {
        (&first, &second)
    } else {
        (&second, &first)
    };
    assert_reservation(&app, &workspace, won, &accepted, "delivered").await;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.rental_reservations WHERE workspace_id=$1",
    )
    .bind(&workspace)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(count, 1);
    let stopped = post(
        &mut owner,
        &format!("{VMS}/{id}/stop"),
        json!({"requestKey":"free-hold"}),
        StatusCode::OK,
    )
    .await;
    let next = post(&mut owner, VMS, retry, StatusCode::OK).await;
    assert_ne!(next["id"], id);
    assert_reservation(&app, &workspace, won, &stopped, "settled").await;
    assert_reservation(&app, &workspace, lost, &next, "delivered").await;
}

/// Exercise path-bound requests and the equivalent quote-only action inputs.
/// Restores create a fresh VM and runner cancellation changes only the simulated job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_and_runner_actions_agree_with_the_console_routes() {
    let Some(app) = simulator().await else { return };
    let (mut owner, workspace, _) = team_owner(&app, "rental-copy").await;
    let quote = post(&mut owner, QUOTE, vm(600), StatusCode::OK).await;
    let guest = post(
        &mut owner,
        VMS,
        confirm(&quote, "create-vm"),
        StatusCode::OK,
    )
    .await;
    let capture = json!({"kind":"snapshot","sourceId":guest["id"],"gib":64,
                         "region":"test-1","seconds":3600});
    let quote = tool(&mut owner, 1, "compute__rentals__quote", capture).await;
    let snapshot = post(
        &mut owner,
        "/v1/compute/snapshots",
        confirm(&quote, "snapshot-01"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(snapshot["gib"], 32);
    assert_eq!(snapshot["state"], "ready");
    assert_reservation(&app, &workspace, &quote, &snapshot, "delivered").await;
    let source = snapshot["id"].as_str().unwrap();
    let restore = json!({"kind":"vm","size":"c4","operation":"restore","sourceId":source,
                         "region":"test-1","seconds":600});
    let quote = post(&mut owner, QUOTE, restore, StatusCode::OK).await;
    let order = confirm(&quote, "restore-01");
    let path = format!("/v1/compute/snapshots/{source}/restore");
    let restored = post(&mut owner, &path, order.clone(), StatusCode::OK).await;
    assert_ne!(restored["id"], guest["id"]);
    assert_reservation(&app, &workspace, &quote, &restored, "delivered").await;
    assert_eq!(restored["sourceId"], source);
    let replay = tool(&mut owner, 2, "compute__snapshots__restore", order.clone()).await;
    assert_eq!(replay, restored);
    post(
        &mut owner,
        "/v1/compute/snapshots/another/restore",
        order,
        StatusCode::CONFLICT,
    )
    .await;
    let copies = get(&mut owner, "/v1/compute/snapshots").await;
    assert_eq!(copies["items"][0]["id"], source);
    assert_eq!(copies["items"][0]["state"], "ready");

    let job = json!({"kind":"runner","region":"test-1","seconds":600,"size":"c8",
                     "repository":"example/repo","jobRef":"ci:42.1"});
    let quote = post(&mut owner, QUOTE, job, StatusCode::OK).await;
    let runner = tool(
        &mut owner,
        3,
        "compute__runners__create",
        confirm(&quote, "runner-01"),
    )
    .await;
    assert_eq!(runner["state"], "running");
    let id = runner["id"].as_str().unwrap();
    let path = format!("/v1/compute/runners/{id}/cancel");
    let cancelled = post(
        &mut owner,
        &path,
        json!({"requestKey":"cancel-01"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["heldNanoUsd"], "0");
    let replay = post(
        &mut owner,
        "/v1/actions/compute.runners.cancel",
        json!({"input":{"id":id,"requestKey":"cancel-01"}}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay, cancelled);
    assert_reservation(&app, &workspace, &quote, &cancelled, "settled").await;
    let jobs = get(&mut owner, "/v1/compute/runners").await;
    assert_eq!(jobs["items"], json!([cancelled]));
    let usage = post(
        &mut owner,
        "/v1/actions/compute.rentals.usage",
        json!({"input":{}}),
        StatusCode::OK,
    )
    .await;
    assert_usage(&usage, 4);
    assert_eq!(usage["items"][0], cancelled);
    assert_eq!(usage["items"][1]["id"], restored["id"]);
    assert_eq!(usage["items"][2]["id"], source);
    assert_eq!(usage["items"][3]["id"], guest["id"]);
    assert_eq!(
        get(&mut owner, VMS).await["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

// The assembled app shares a job table across tests. The test harness keeps all
// three simulator jobs for these explicit calls, including the fallback attempt.
const PLACE: &str = "compute.place_simulation";
const CONFIRM: &str = "compute.confirm_simulation";
const FINISH: &str = "compute.finish_simulation";

async fn queued_simulator() -> Option<App> {
    app_with(
        "http://localhost:8970",
        json!({"compute":{"rental_simulation":true,"rental_queued_delivery":true}}),
    )
    .await
}

fn instant(value: &Value) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(
        value.as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap()
}

struct Delivery<'a> {
    app: &'a App,
    workspace: &'a str,
    operation: &'a str,
    id: &'a str,
}

impl<'a> Delivery<'a> {
    async fn queued(app: &'a App, workspace: &'a str, quote: &Value, lease: &'a Value) -> Self {
        assert_eq!(quote["queuedDelivery"], true);
        assert_eq!(quote["placementWindowSeconds"], 120);
        assert_eq!(lease["state"], "queued");
        for key in ["startedAt", "deadline", "endedAt"] {
            assert!(lease.get(key).is_none(), "{key}");
        }
        assert_eq!(lease["heldNanoUsd"], quote["totalNanoUsd"]);
        assert_reservation(app, workspace, quote, lease, "reserved").await;
        assert_eq!(lease["releasedNanoUsd"], "0");
        assert_eq!(lease["accruedNanoUsd"], "0");
        assert_eq!(lease["billedSeconds"], 0);
        let queued = instant(&lease["queuedAt"]);
        let deadline = instant(&lease["placementDeadline"]);
        assert_eq!(deadline - queued, time::Duration::seconds(120));
        let order = Self {
            app,
            workspace,
            operation: lease["operationId"].as_str().unwrap(),
            id: lease["id"].as_str().unwrap(),
        };
        let times = order.jobs(PLACE).await;
        assert_eq!(times.len(), 2);
        let now: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(app.inspect())
            .await
            .unwrap();
        assert!(times[0] <= now);
        assert_eq!(times[1], deadline);
        order.assert_unplaced().await;
        order
    }

    fn payload(&self) -> Value {
        json!({"workspace":self.workspace,"operation":self.operation})
    }

    async fn jobs(&self, kind: &str) -> Vec<time::OffsetDateTime> {
        let jobs: Vec<(Value, time::OffsetDateTime)> = sqlx::query_as(
            "SELECT payload,COALESCE(run_at, created_at) AS due FROM one_job
             WHERE kind=$1 AND payload->>'operation'=$2 ORDER BY due, id",
        )
        .bind(kind)
        .bind(self.operation)
        .fetch_all(self.app.inspect())
        .await
        .unwrap();
        jobs.into_iter()
            .map(|(payload, at)| {
                assert_eq!(payload, self.payload());
                at
            })
            .collect()
    }

    async fn run(&self, kind: &str) {
        let handler = self.app.jobs.handler(kind).unwrap();
        let result = handler.run(self.payload()).await;
        assert!(
            matches!(result, ever_one_plugin_api::JobOutcome::Done),
            "{kind} {result:?}"
        );
    }

    async fn receipts(&self) -> Vec<(String, i64)> {
        sqlx::query_as(
            "SELECT resource_id,started_us FROM p_compute.rental_placements
             WHERE workspace_id=$1 AND operation_id=$2",
        )
        .bind(self.workspace)
        .bind(self.operation)
        .fetch_all(self.app.inspect())
        .await
        .unwrap()
    }

    async fn events(&self) -> Vec<(String, Value)> {
        sqlx::query_as(
            "SELECT event_type,data FROM one_outbox
             WHERE topic=$1 AND data->>'operationId'=$2
               AND event_type IN ('compute.simulation_opened','compute.simulation_closed')
             ORDER BY seq",
        )
        .bind(format!("compute:{}", self.workspace))
        .bind(self.operation)
        .fetch_all(self.app.inspect())
        .await
        .unwrap()
    }

    async fn assert_unplaced(&self) {
        assert!(self.receipts().await.is_empty());
        assert!(self.events().await.is_empty());
        assert!(self.jobs(CONFIRM).await.is_empty());
        assert!(self.jobs(FINISH).await.is_empty());
    }

    async fn assert_released(&self, row: &Value, state: &str, quote: &Value) {
        assert_eq!(row["state"], state);
        assert!(row["endedAt"].is_string());
        assert!(row.get("startedAt").is_none());
        assert!(row.get("deadline").is_none());
        assert_eq!(row["billedSeconds"], 0);
        assert_eq!(row["accruedNanoUsd"], "0");
        assert_eq!(row["heldNanoUsd"], "0");
        assert_eq!(row["releasedNanoUsd"], quote["totalNanoUsd"]);
        assert_reservation(self.app, self.workspace, quote, row, state).await;
        self.assert_unplaced().await;
    }
}

/// Losing the first response and retrying through another client or worker cannot
/// duplicate the placement, shift the start time or put queue time on the meter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_delivery_replays_one_assignment_and_meters_from_the_receipt() {
    let Some(app) = queued_simulator().await else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "queued-retry").await;
    let catalog = get(&mut owner, "/v1/compute/rentals/catalog").await;
    assert_eq!(catalog["queuedDelivery"], true);
    assert_eq!(catalog["placementWindowSeconds"], 120);
    let quote = post(&mut owner, QUOTE, vm(600), StatusCode::OK).await;
    let input = confirm(&quote, "queued-retry");
    let mut twin = owner.twin();
    let (queued, replay) = tokio::join!(
        post(&mut owner, VMS, input.clone(), StatusCode::OK),
        post(&mut twin, CREATE, json!({"input":input}), StatusCode::OK)
    );
    assert_eq!(queued, replay);
    let order = Delivery::queued(&app, &workspace, &quote, &queued).await;
    let path = format!("{VMS}/{}", order.id);
    assert_eq!(get(&mut owner, &path).await, queued);
    assert_eq!(get(&mut owner, VMS).await["items"], json!([queued]));
    let usage = get(&mut owner, USAGE).await;
    assert_usage(&usage, 1);
    assert_eq!(usage["items"], json!([queued]));
    assert_eq!(usage["periods"], json!([]));

    // This sample is from the same clock as the worker. Even a small delay
    // in the queue must move the entire 600-second interval forward.
    let before: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(app.inspect())
        .await
        .unwrap();
    tokio::join!(order.run(PLACE), order.run(PLACE));
    let receipts = order.receipts().await;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].0, order.id);
    let started =
        time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(receipts[0].1) * 1000).unwrap();
    assert!(started >= before && started > instant(&queued["queuedAt"]));
    assert_reservation(&app, &workspace, &quote, &queued, "reserved").await;
    assert!(order.events().await.is_empty());
    assert!(order.jobs(FINISH).await.is_empty());
    assert_eq!(order.jobs(CONFIRM).await.len(), 1);

    // Re-deliver the confirmation and the original placement after the
    // acknowledgment was lost. The HTTP receipt stays stable across retries.
    tokio::join!(order.run(CONFIRM), order.run(CONFIRM));
    order.run(PLACE).await;
    assert_eq!(post(&mut owner, VMS, input, StatusCode::OK).await, queued);
    assert_eq!(order.receipts().await, receipts);
    assert_eq!(order.jobs(PLACE).await.len(), 2);
    assert_eq!(order.jobs(CONFIRM).await.len(), 1);
    let delivered = get(&mut owner, &path).await;
    assert_eq!(delivered["state"], "ready");
    for key in ["operationId", "queuedAt", "placementDeadline"] {
        assert_eq!(delivered[key], queued[key]);
    }
    assert_eq!(instant(&delivered["startedAt"]), started);
    assert_reservation(&app, &workspace, &quote, &delivered, "delivered").await;
    let deadline = started + time::Duration::seconds(600);
    assert_eq!(instant(&delivered["deadline"]), deadline);
    assert_eq!(order.jobs(FINISH).await, [deadline]);
    let events = order.events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "compute.simulation_opened");
    assert_eq!(events[0].1["at"], delivered["startedAt"]);
    assert_eq!(events[0].1["billedSeconds"], 0);

    // The full capacity ceiling is held while a snapshot waits. Confirmation
    // releases the unused half after the driver reports the 32 GiB disk.
    let quote = post(
        &mut owner,
        QUOTE,
        json!({"kind":"snapshot","gib":64,"seconds":600,"region":"test-1","sourceId":order.id}),
        StatusCode::OK,
    )
    .await;
    let queued = tool(
        &mut owner,
        1,
        "compute__snapshots__create",
        confirm(&quote, "queued-copy"),
    )
    .await;
    let copy = Delivery::queued(&app, &workspace, &quote, &queued).await;
    let copies = "/v1/compute/snapshots";
    assert_eq!(get(&mut owner, copies).await["items"], json!([queued]));
    copy.run(PLACE).await;
    copy.run(CONFIRM).await;
    let snapshot = get(&mut owner, &format!("{copies}/{}", copy.id)).await;
    assert_eq!(snapshot["state"], "ready");
    assert_eq!(snapshot["gib"], 32);
    assert_eq!(snapshot["releasedNanoUsd"], "134400");
    assert_reservation(&app, &workspace, &quote, &snapshot, "delivered").await;
    assert_usage(&get(&mut owner, USAGE).await, 2);
}

/// An equal-dollar disagreement cannot be detected from the team sum. Refuse
/// admission and placement without consuming a second quote or starting time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reservation_disagreement_blocks_new_orders_and_dispatch() {
    let Some(app) = queued_simulator().await else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "queued-disagreement").await;
    let q = post(&mut owner, QUOTE, vm(600), StatusCode::OK).await;
    let input = confirm(&q, "hold-existing");
    let queued = post(&mut owner, VMS, input.clone(), StatusCode::OK).await;
    let order = Delivery::queued(&app, &workspace, &q, &queued).await;
    let second = post(&mut owner, QUOTE, vm(600), StatusCode::OK).await;
    // Only the fresh synthetic team's reservation is changed.
    let result = sqlx::query(
        "UPDATE p_compute.rental_reservations SET rate_version='fixture-drift'
         WHERE workspace_id=$1 AND operation_id=$2",
    )
    .bind(&workspace)
    .bind(order.operation)
    .execute(app.inspect())
    .await
    .unwrap();
    assert_eq!(result.rows_affected(), 1);
    post(
        &mut owner,
        VMS,
        confirm(&second, "hold-next"),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    let status_path = format!("{VMS}/quotes/{}", second["quoteId"].as_str().unwrap());
    assert_eq!(get(&mut owner, &status_path).await, second);
    assert_eq!(post(&mut owner, VMS, input, StatusCode::OK).await, queued);
    let handler = app.jobs.handler(PLACE).unwrap();
    assert!(matches!(
        handler.run(order.payload()).await,
        ever_one_plugin_api::JobOutcome::Park(_)
    ));
    order.assert_unplaced().await;
    assert_usage(&get(&mut owner, USAGE).await, 1);
    let counts: (i64,i64,i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM p_compute.rental_reservations WHERE workspace_id=$1),
                (SELECT count(*) FROM one_job WHERE kind=$2 AND payload->>'workspace'=$1),
                (SELECT count(*) FROM one_audit WHERE action='compute.rental_simulated' AND workspace_id=$1)",
    ).bind(&workspace).bind(PLACE).fetch_one(app.inspect()).await.unwrap();
    assert_eq!(counts, (1, 2, 1));
}

/// Both cancellation entry points must fence a delayed assignment. Retry the
/// stop and both scheduled deliveries against the same operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_queued_machines_and_runners_releases_the_entire_hold() {
    let Some(app) = queued_simulator().await else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "queued-cancel").await;
    let runners = "/v1/compute/runners";
    let job = json!({"kind":"runner","region":"test-1","seconds":600,"size":"c8",
        "repository":"example/repo","jobRef":"queued-ci"});
    for (path, intent, command) in [(VMS, vm(600), "stop"), (runners, job, "cancel")] {
        let q = post(&mut owner, QUOTE, intent, StatusCode::OK).await;
        let queued = post(
            &mut owner,
            path,
            confirm(&q, &format!("admit-{command}")),
            StatusCode::OK,
        )
        .await;
        let order = Delivery::queued(&app, &workspace, &q, &queued).await;
        assert_eq!(get(&mut owner, path).await["items"], json!([queued]));
        let resource = format!("{path}/{}", order.id);
        let stop = format!("{resource}/{command}");
        let input = json!({"requestKey":format!("queued-{command}")});
        let cancelled = post(&mut owner, &stop, input.clone(), StatusCode::OK).await;
        tokio::join!(order.run(PLACE), order.run(PLACE));
        assert_eq!(
            post(&mut owner, &stop, input, StatusCode::OK).await,
            cancelled
        );
        assert_eq!(get(&mut owner, &resource).await, cancelled);
        order.assert_released(&cancelled, "cancelled", &q).await;
    }
    let report = get(&mut owner, USAGE).await;
    assert_usage(&report, 2);
    assert_eq!(report["periods"], json!([]));
    assert_eq!(report["availableNanoUsd"], report["limitNanoUsd"]);
}

/// A durable placement wins even if the worker has not confirmed it. Exercise
/// that ordering first, then race the first assignment against the stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_racing_assignment_settles_only_a_recorded_delivery() {
    let Some(app) = queued_simulator().await else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "queued-settle").await;
    for (attempt, assigned) in [(1, true), (2, false)] {
        let q = post(&mut owner, QUOTE, vm(600), StatusCode::OK).await;
        let queued = post(
            &mut owner,
            VMS,
            confirm(&q, &format!("assign-vm-{attempt}")),
            StatusCode::OK,
        )
        .await;
        let order = Delivery::queued(&app, &workspace, &q, &queued).await;
        if assigned {
            order.run(PLACE).await;
            assert_eq!(order.receipts().await.len(), 1);
            assert!(order.events().await.is_empty());
            assert_eq!(order.jobs(CONFIRM).await.len(), 1);
        }

        let input = json!({"requestKey":format!("assign-stop-{attempt}")});
        let stop = format!("{VMS}/{}/stop", order.id);
        let (ended, ()) = tokio::join!(
            post(&mut owner, &stop, input.clone(), StatusCode::OK),
            order.run(PLACE)
        );
        let receipts = order.receipts().await;
        if receipts.is_empty() {
            assert!(!assigned);
            order.assert_released(&ended, "cancelled", &q).await;
        } else {
            assert_eq!(receipts.len(), 1);
            assert_eq!(ended["state"], "stopped");
            assert_eq!(
                instant(&ended["startedAt"]).unix_timestamp_nanos(),
                i128::from(receipts[0].1) * 1000
            );
            assert_eq!(ended["heldNanoUsd"], "0");
            let events = order.events().await;
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].0, "compute.simulation_opened");
            assert_eq!(events[0].1["at"], ended["startedAt"]);
            assert_eq!(events[1].0, "compute.simulation_closed");
            assert_eq!(events[1].1["at"], ended["endedAt"]);
            for key in ["billedSeconds", "accruedNanoUsd", "releasedNanoUsd"] {
                assert_eq!(events[1].1[key], ended[key]);
            }
            tokio::join!(order.run(CONFIRM), order.run(CONFIRM));
            assert_eq!(order.events().await, events);
            assert_reservation(&app, &workspace, &q, &ended, "settled").await;
        }
        assert_eq!(post(&mut owner, &stop, input, StatusCode::OK).await, ended);
        let report = get(&mut owner, USAGE).await;
        assert_usage(&report, attempt);
        assert_eq!(report["items"][0], ended);
    }
}

/// A withdrawal binds the reviewed operation. Once a placement receipt exists,
/// even an unacknowledged one, the manager must use the ordinary stop path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managers_can_withdraw_only_before_the_placement_receipt() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({"compute":{"rental_simulation":true,"rental_queued_delivery":true,
            "rental_agent_limits":{"per_order_nano_usd":1_800_000,"budget_nano_usd":2_000_000,
                "max_concurrent":1,"max_seconds":600}}}),
    )
    .await
    else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "withdraw-manager").await;
    let (mut other, _, _) = team_owner(&app, "withdraw-other").await;
    let scopes = json!(["compute:read", "compute:manage", "compute:spend"]);
    let mut agent = keyed(&app, &personal_key(&mut owner, scopes).await);
    for (key, placed) in [("before-place", false), ("after-place", true)] {
        let input = authorize_order(&mut owner, &mut agent, key).await;
        let lease = tool(&mut agent, 3, "compute__rentals__create", input.clone()).await;
        let list = get(&mut owner, APPROVALS).await;
        assert_eq!(list["items"], json!([]));
        assert_eq!(list["queued"].as_array().unwrap().len(), 1);
        let q = &list["queued"][0];
        assert_eq!(q["operationId"], lease["operationId"]);
        assert_eq!(q["quoteId"], input["quoteId"]);
        let order = Delivery::queued(&app, &workspace, q, &lease).await;
        let path = format!("{VMS}/quotes/{}/decide", q["quoteId"].as_str().unwrap());
        let decision = json!({"decision":"withdraw","operationId":lease["operationId"],
                               "maxNanoUsd":q["totalNanoUsd"]});
        let mut action = decision.clone();
        action["id"] = q["quoteId"].clone();
        assert_mcp_denied(
            &mut owner,
            "compute__rentals__decide_approval",
            action.clone(),
        )
        .await;
        assert_mcp_denied(&mut agent, "compute__rentals__decide_approval", action).await;
        post(&mut other, &path, decision.clone(), StatusCode::NOT_FOUND).await;
        assert_eq!(get(&mut other, APPROVALS).await["queued"], json!([]));
        if placed {
            order.run(PLACE).await;
            assert_eq!(order.receipts().await.len(), 1);
            assert!(order.events().await.is_empty());
            assert_eq!(get(&mut owner, APPROVALS).await["queued"], json!([]));
            post(&mut owner, &path, decision.clone(), StatusCode::CONFLICT).await;
            order.run(CONFIRM).await;
            post(&mut owner, &path, decision, StatusCode::CONFLICT).await;
            let current = get(&mut owner, &format!("{VMS}/{}", order.id)).await;
            assert_eq!(current["state"], "ready");
            assert_reservation(&app, &workspace, q, &current, "delivered").await;
        } else {
            let mut twin = owner.twin();
            let (left, right) = tokio::join!(
                post(&mut owner, &path, decision.clone(), StatusCode::OK),
                post(&mut twin, &path, decision.clone(), StatusCode::OK)
            );
            assert_eq!(left, right);
            assert_eq!(left["approval"], "withdrawn");
            assert_eq!(left["releasedNanoUsd"], "1800000");
            order.run(PLACE).await;
            let report = get(&mut owner, USAGE).await;
            order
                .assert_released(&report["items"][0], "cancelled", q)
                .await;
            assert_eq!(report["agentBudget"]["active"], 0);
            assert_eq!(get(&mut owner, APPROVALS).await["queued"], json!([]));
            assert_eq!(
                tool(&mut agent, 4, "compute__rentals__create", input).await,
                lease
            );
        }
        let withdrawals: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM one_audit WHERE action='compute.rental_approval'
             AND workspace_id=$1 AND data->>'approval'='withdrawn' AND data->>'operationId'=$2",
        )
        .bind(&workspace)
        .bind(order.operation)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert_eq!(withdrawals, if placed { 0 } else { 1 });
    }
}

/// The manager's approval does not let a paused key place a queued machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_key_before_placement_releases_agent_and_team_budgets() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({"compute":{"rental_simulation":true,"rental_queued_delivery":true,
            "rental_agent_limits":{"per_order_nano_usd":1_800_000,"budget_nano_usd":2_000_000,
                "max_concurrent":2,"max_seconds":600}}}),
    )
    .await
    else {
        return;
    };
    let (mut owner, workspace, _) = team_owner(&app, "queued-paused").await;
    let issued = post(
        &mut owner,
        "/v1/account/api-keys",
        json!({"name":"queued-order","scopes":["compute:read","compute:manage","compute:spend"]}),
        StatusCode::CREATED,
    )
    .await;
    let mut agent = keyed(&app, issued["key"].as_str().unwrap());
    let id = issued["id"].as_str().unwrap();
    let q = post(&mut agent, QUOTE, vm(600), StatusCode::OK).await;
    let path = format!("{VMS}/quotes/{}", q["quoteId"].as_str().unwrap());
    post(
        &mut agent,
        &format!("{path}/request"),
        json!({}),
        StatusCode::OK,
    )
    .await;
    post(
        &mut owner,
        &format!("{path}/decide"),
        json!({"decision":"approve","maxNanoUsd":q["totalNanoUsd"]}),
        StatusCode::OK,
    )
    .await;
    let queued = post(
        &mut agent,
        VMS,
        confirm(&q, "paused-assignment"),
        StatusCode::OK,
    )
    .await;
    assert!(!queued.to_string().contains(id));
    let order = Delivery::queued(&app, &workspace, &q, &queued).await;
    let before = get(&mut owner, USAGE).await;
    assert_eq!(before["agentBudget"]["committedNanoUsd"], q["totalNanoUsd"]);
    let (status, _) = owner
        .call(
            Method::POST,
            &format!("/v1/account/api-keys/{id}:pause"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    order.run(PLACE).await;
    order.run(PLACE).await;
    let failed = get(&mut owner, &format!("{VMS}/{}", order.id)).await;
    order.assert_released(&failed, "failed", &q).await;
    let after = get(&mut owner, USAGE).await;
    assert_usage(&after, 1);
    assert!(!after.to_string().contains(id));
    assert_eq!(after["items"], json!([failed]));
    assert_eq!(after["availableNanoUsd"], after["limitNanoUsd"]);
    assert_eq!(after["agentBudget"]["committedNanoUsd"], "0");
    assert_eq!(after["agentBudget"]["active"], 0);
}
