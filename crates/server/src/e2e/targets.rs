//! Compute targets end to end (spec 024 / H03) on the assembled app and real Postgres: a server is
//! a node target for its whole life, targets are scoped to their workspace, and a platform target
//! reaches a workspace only through an offer.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::Row as _;

use super::{App, Client, app, billing_until, pay, run_job, unique};

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

/// Creates a team for `client` (it becomes the active workspace) and returns its id.
async fn team(client: &mut Client, name: &str) -> String {
    let (status, team) = client
        .call(Method::POST, "/v1/teams", Some(json!({ "name": name })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    team["id"].as_str().unwrap().to_owned()
}

/// Puts the client's team on the Pro plan (servers of one's own come with it, R120).
async fn pro(app: &App, client: &mut Client) {
    let (_, checkout) = client
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    pay(client, checkout["url"].as_str().unwrap()).await;
    billing_until(app, client, |b| b["plan"]["key"] == "pro").await;
}

async fn targets(client: &mut Client, scope: &str) -> Vec<Value> {
    let (status, list) = client
        .call(
            Method::GET,
            &format!("/v1/compute/targets?scope={scope}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list.as_array().unwrap().clone()
}

/// How many `compute.targets_changed` events name `target` on a workspace's topic.
async fn announced(pool: &sqlx::PgPool, workspace: &str, target: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox
          WHERE topic = $1 AND event_type = 'compute.targets_changed' AND data->>'id' = $2",
    )
    .bind(format!("compute:{workspace}"))
    .bind(target)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Staff with the `compute` scope, stepped up, with a team of their own.
pub(super) async fn staff(app: &App) -> Client {
    let mut sam = app.sign_in(&unique("tstaff")).await;
    team(&mut sam, &format!("Capacity {}", tag())).await;
    let (_, me) = sam.call(Method::GET, "/v1/auth/me", None).await;
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, 'e2e')",
    )
    .bind(me["account"]["id"].as_str().unwrap())
    .bind(vec!["compute".to_owned()])
    .execute(app.inspect())
    .await
    .unwrap();
    let (_, enrolled) = sam
        .call(Method::POST, "/v1/admin/totp/enroll", Some(json!({})))
        .await;
    let secret =
        ever_one_plugin_admin::totp::base32_decode(enrolled["secret"].as_str().unwrap()).unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let code = ever_one_plugin_admin::totp::code_at(&secret, now / 30, 6);
    let (status, elevated) = sam
        .call(
            Method::POST,
            "/v1/admin/totp/confirm",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{elevated}");
    sam
}

/// A-H03-2: a server gets its node target when it is created, the target's capabilities and health
/// follow the server's heartbeat (silent for three beats is `unreachable`, and nothing is touched),
/// a server without a target is healed by the sweep, and deleting the server tombstones the target
/// in the same transaction, whichever path deletes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn servers_are_node_targets() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("tgt")).await;
    let ws = team(&mut owner, &format!("Targets {}", tag())).await;
    pro(&app, &mut owner).await;
    assert_eq!(
        targets(&mut owner, "all").await,
        [] as [serde_json::Value; 0]
    );

    let (status, server) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "box-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    let server_id = server["id"].as_str().unwrap().to_owned();
    let target_id = format!("tgt_{}", &server_id[4..]);

    // The target exists with the server, before any agent connected: nothing is claimed.
    let list = targets(&mut owner, "all").await;
    assert_eq!(list.len(), 1, "{list:?}");
    let t = &list[0];
    assert_eq!(t["id"], target_id.as_str());
    assert_eq!(t["kind"], "node");
    assert_eq!(t["scope"], "workspace");
    assert_eq!(t["name"], "box-1");
    assert_eq!(t["config"]["server_id"], server_id.as_str());
    assert_eq!(t["health"], "unknown");
    assert_eq!(t["capabilities"]["arch"], json!([]));
    assert_eq!(t["capabilities"]["exec"], false);
    assert_eq!(announced(pool, &ws, &target_id).await, 1, "created");

    // The agent's heartbeat: facts become capabilities and capacity, and the node is healthy.
    let beat = |seconds_ago: f64| {
        let server_id = server_id.clone();
        async move {
            sqlx::query(
                "UPDATE p_compute.servers
                    SET info = $2, last_seen_at = now() - make_interval(secs => $3)
                  WHERE id = $1",
            )
            .bind(&server_id)
            .bind(json!({ "arch": "aarch64", "cpus": 4, "memory_mib": 7900, "os": "linux" }))
            .bind(seconds_ago)
            .execute(pool)
            .await
            .unwrap();
        }
    };
    beat(0.0).await;
    let path = format!("/v1/compute/targets/{target_id}");
    let (status, t) = owner.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{t}");
    assert_eq!(t["health"], "healthy");
    assert_eq!(t["capabilities"]["arch"], json!(["arm64"]));
    assert_eq!(t["capacity"], json!({ "cpus": 4, "memory_mib": 7900 }));
    let (status, caps) = owner
        .call(Method::GET, &format!("{path}/capabilities"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{caps}");
    assert_eq!(caps["capabilities"], t["capabilities"]);
    assert_eq!(caps["kind"], "node");

    // The sweep writes the change down and announces it once.
    let stored_health = || async {
        sqlx::query_scalar::<_, String>("SELECT health FROM p_compute.targets WHERE id = $1")
            .bind(&target_id)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    run_job(&app, "compute.targets_sweep").await;
    assert_eq!(stored_health().await, "healthy");
    assert_eq!(announced(pool, &ws, &target_id).await, 2, "became healthy");
    run_job(&app, "compute.targets_sweep").await;
    assert_eq!(announced(pool, &ws, &target_id).await, 2, "nothing changed");

    // Two missed beats are still healthy (the control); three are unreachable.
    beat(45.0).await;
    let (_, t) = owner.call(Method::GET, &path, None).await;
    assert_eq!(t["health"], "healthy");
    beat(61.0).await;
    let (_, t) = owner.call(Method::GET, &path, None).await;
    assert_eq!(t["health"], "unreachable");
    run_job(&app, "compute.targets_sweep").await;
    assert_eq!(stored_health().await, "unreachable");
    assert_eq!(
        announced(pool, &ws, &target_id).await,
        3,
        "became unreachable"
    );
    // Nothing else happened to it: the target and its server are still there.
    let live: bool = sqlx::query_scalar(
        "SELECT t.deleted_at IS NULL AND s.deleted_at IS NULL
           FROM p_compute.targets t JOIN p_compute.servers s ON s.id = t.server_id
          WHERE t.id = $1",
    )
    .bind(&target_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(live, "an unreachable node keeps its target and its server");

    // A second server of the same name: targets are named uniquely, so it gets a suffix.
    let (status, twin) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "box-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{twin}");
    let names: Vec<String> = targets(&mut owner, "workspace")
        .await
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&"box-1".to_owned()));
    assert!(
        names.iter().any(|n| n.starts_with("box-1-")),
        "the twin's target carries its id's tail: {names:?}"
    );

    // A node target goes with its server: it cannot be removed on its own.
    let (status, refused) = owner.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    // A server that has no target (a row from before the registry) is healed by the sweep, once.
    let legacy = format!("srv_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_compute.servers (id, workspace_id, name, kind, token_hash)
         VALUES ($1, $2, 'legacy', 'byo', $1)",
    )
    .bind(&legacy)
    .bind(&ws)
    .execute(pool)
    .await
    .unwrap();
    let of_legacy = || async {
        sqlx::query(
            "SELECT count(*) AS n, bool_and(deleted_at IS NULL) AS live, min(id) AS id
               FROM p_compute.targets WHERE server_id = $1",
        )
        .bind(&legacy)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(of_legacy().await.get::<i64, _>("n"), 0, "the control");
    run_job(&app, "compute.targets_sweep").await;
    run_job(&app, "compute.targets_sweep").await;
    let healed = of_legacy().await;
    assert_eq!(
        healed.get::<i64, _>("n"),
        1,
        "one target, however often it runs"
    );
    assert_eq!(
        healed.get::<String, _>("id"),
        format!("tgt_{}", &legacy[4..])
    );

    // Deleting the server tombstones its target in the same transaction.
    let (status, _) = owner
        .call(
            Method::DELETE,
            &format!("/v1/compute/servers/{server_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let same: bool = sqlx::query_scalar(
        "SELECT t.deleted_at IS NOT NULL AND t.deleted_at = s.deleted_at
           FROM p_compute.targets t JOIN p_compute.servers s ON s.id = t.server_id
          WHERE s.id = $1",
    )
    .bind(&server_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(same, "the target is tombstoned at the server's own instant");
    assert_eq!(announced(pool, &ws, &target_id).await, 4, "removed");
    let (status, _) = owner.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        !targets(&mut owner, "all")
            .await
            .iter()
            .any(|t| t["id"] == target_id.as_str())
    );
    // Any other path that deletes a server (a lapsed plan, a deleted team) is one UPDATE: the
    // trigger takes the target with it.
    sqlx::query("UPDATE p_compute.servers SET deleted_at = now() WHERE id = $1")
        .bind(&legacy)
        .execute(pool)
        .await
        .unwrap();
    assert!(!of_legacy().await.get::<bool, _>("live"));
}

/// A-H03-4: a workspace creates targets, reads them on every surface, and no other workspace can
/// list, read, describe or remove them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn targets_are_scoped_to_their_workspace() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let mut alice = app.sign_in(&unique("tga")).await;
    let ws_a = team(&mut alice, &format!("Alpha {}", tag())).await;
    let mut bob = app.sign_in(&unique("tgb")).await;
    let ws_b = team(&mut bob, &format!("Beta {}", tag())).await;

    let create = |body: Value| (Method::POST, "/v1/compute/targets", Some(body));
    let (m, p, b) = create(json!({
        "kind": "fake", "name": "lab", "labels": { "team": "payments" },
        "config": { "profile": "slow" },
    }));
    let (status, lab) = alice.call(m, p, b).await;
    assert_eq!(status, StatusCode::CREATED, "{lab}");
    let lab_id = lab["id"].as_str().unwrap().to_owned();
    assert!(lab_id.starts_with("tgt_"));
    assert_eq!(lab["scope"], "workspace");
    assert_eq!(lab["kind"], "fake");
    assert_eq!(lab["labels"]["team"], "payments");
    assert_eq!(lab["config"]["profile"], "slow");
    assert_eq!(lab["health"], "unknown");
    // The fake's adapter states what it can do.
    assert_eq!(lab["capabilities"]["exec"], true);
    assert_eq!(lab["capabilities"]["protocols"]["udp"], true);
    let (m, p, b) = create(json!({ "kind": "kubernetes", "name": "cluster-1" }));
    let (status, cluster) = alice.call(m, p, b).await;
    assert_eq!(status, StatusCode::CREATED, "{cluster}");
    // The kubernetes kind has its adapter now (spec H07): it serves exec through `pods/exec`
    // on every cluster, before discovery has run.
    assert_eq!(cluster["capabilities"]["exec"], true);
    let (m, p, b) = create(json!({
        "kind": "fake", "name": "limited",
        "config": { "capabilities": { "arch": ["x86_64"], "protocols": { "tcp": true } } },
    }));
    let (status, limited) = alice.call(m, p, b).await;
    assert_eq!(status, StatusCode::CREATED, "{limited}");
    assert_eq!(limited["capabilities"]["protocols"]["udp"], false);
    assert_eq!(limited["capabilities"]["exec"], false);
    assert_eq!(announced(pool, &ws_a, &lab_id).await, 1);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'compute.target_created' AND target = $1",
    )
    .bind(format!("target:{lab_id}"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // What is refused, each with its reason.
    for (body, status, says) in [
        (
            json!({ "kind": "node", "name": "n1" }),
            StatusCode::BAD_REQUEST,
            "",
        ),
        (
            json!({ "kind": "vm-host", "name": "v1" }),
            StatusCode::BAD_REQUEST,
            "",
        ),
        (
            json!({ "kind": "fake", "name": "Bad Name" }),
            StatusCode::BAD_REQUEST,
            "name",
        ),
        (
            json!({ "kind": "fake", "name": "lab" }),
            StatusCode::CONFLICT,
            "name-taken",
        ),
        (
            json!({ "kind": "gitops", "name": "repo", "config": { "api_token": "hunter2" } }),
            StatusCode::BAD_REQUEST,
            "api_token",
        ),
        (
            json!({ "kind": "fake", "name": "typo", "config": { "capabilities": { "teleport": true } } }),
            StatusCode::BAD_REQUEST,
            "capabilities",
        ),
        (
            json!({ "kind": "fake", "name": "sys", "labels": { "ever.kind": "x" } }),
            StatusCode::BAD_REQUEST,
            "ever.",
        ),
    ] {
        let (m, p, b) = create(body.clone());
        let (got, answer) = alice.call(m, p, b).await;
        assert_eq!(got, status, "{body}: {answer}");
        let text = answer.to_string();
        assert!(text.contains(says), "{body}: {answer}");
        assert!(!text.contains("hunter2"), "a refusal never repeats a value");
    }
    assert_eq!(targets(&mut alice, "workspace").await.len(), 3);

    // Another workspace: none of Alpha's listed, and every direct access answers as if it did not
    // exist. A platform target may show while a parallel test offers one to Beta's plan
    // (`platform_targets_reach_workspaces_only_through_offers` offers to `hobby`), so the list
    // holds platform targets only, never a workspace's.
    let listed = targets(&mut bob, "all").await;
    assert!(
        listed.iter().all(|t| t["scope"] == "platform"),
        "{listed:?}"
    );
    let path = format!("/v1/compute/targets/{lab_id}");
    for (method, path) in [
        (Method::GET, path.clone()),
        (Method::GET, format!("{path}/capabilities")),
        (Method::DELETE, path.clone()),
    ] {
        let (status, body) = bob.call(method.clone(), &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
    }
    // The control: the owner reads it, and it is still there after the stranger's delete.
    let (status, mine) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    // Names are per workspace: the other one may use `lab` too.
    let (m, p, b) = create(json!({ "kind": "fake", "name": "lab" }));
    let (status, theirs) = bob.call(m, p, b).await;
    assert_eq!(status, StatusCode::CREATED, "{theirs}");
    assert_ne!(theirs["id"], lab_id.as_str());

    // The same actions over `/v1/actions` and MCP, with the same refusals.
    let (status, listed) = alice
        .call(
            Method::POST,
            "/v1/actions/compute.targets.list",
            Some(json!({ "input": { "scope": "workspace" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed.as_array().unwrap().len(), 3);
    let (status, refused) = bob
        .call(
            Method::POST,
            "/v1/actions/compute.targets.get",
            Some(json!({ "input": { "target": lab_id } })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let rpc = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    for client in [&mut alice, &mut bob] {
        let (status, init) = client
            .call(
                Method::POST,
                "/mcp",
                Some(rpc(
                    1,
                    "initialize",
                    json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                            "clientInfo": { "name": "e2e", "version": "0" } }),
                )),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{init}");
        client
            .call(
                Method::POST,
                "/mcp",
                Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
            )
            .await;
    }
    let (_, tools) = alice
        .call(Method::POST, "/mcp", Some(rpc(2, "tools/list", json!({}))))
        .await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for tool in [
        "compute__targets__list",
        "compute__targets__get",
        "compute__targets__capabilities",
        "compute__targets__create",
        "compute__targets__delete",
    ] {
        assert!(names.contains(&tool), "{tool} in {names:?}");
    }
    let get = rpc(
        3,
        "tools/call",
        json!({ "name": "compute__targets__get", "arguments": { "target": lab_id } }),
    );
    let (_, shown) = alice.call(Method::POST, "/mcp", Some(get.clone())).await;
    assert_eq!(shown["result"]["isError"], false, "{shown}");
    let (_, hidden) = bob.call(Method::POST, "/mcp", Some(get)).await;
    assert_eq!(hidden["result"]["isError"], true, "{hidden}");

    // Removed: gone from every read, and the name is free again.
    let (status, gone) = alice.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["deleted"], true);
    let (status, _) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(announced(pool, &ws_a, &lab_id).await, 2);
    let (m, p, b) = create(json!({ "kind": "fake", "name": "lab" }));
    let (status, again) = alice.call(m, p, b).await;
    assert_eq!(status, StatusCode::CREATED, "{again}");

    // A deleted team's targets go with it.
    let live_of = |ws: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM p_compute.targets WHERE workspace_id = $1 AND deleted_at IS NULL",
        )
        .bind(ws)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(live_of(ws_b.clone()).await, 1, "the control");
    let (status, body) = bob
        .call(Method::DELETE, &format!("/v1/teams/{ws_b}"), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    app.drain_consumers().await;
    assert_eq!(live_of(ws_b.clone()).await, 0);
    assert_eq!(
        live_of(ws_a.clone()).await,
        3,
        "another team's targets stay"
    );
}

/// A-H03-11: a platform target is staff's to create and offer; a workspace sees it only through an
/// offer and never sees what is behind it; a dedicated offer is invisible to every other workspace;
/// an offer by plan reaches the workspaces on that plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_targets_reach_workspaces_only_through_offers() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let mut sam = staff(&app).await;
    let mut alice = app.sign_in(&unique("tpa")).await;
    let ws_a = team(&mut alice, &format!("Alpha {}", tag())).await;
    let mut bob = app.sign_in(&unique("tpb")).await;
    team(&mut bob, &format!("Beta {}", tag())).await;
    let name = format!("shared-{}", tag());

    // Platform scope is staff's: for anyone else it does not exist.
    let platform = json!({ "kind": "fake", "name": name, "scope": "platform",
                           "config": { "profile": "slow" } });
    let (status, refused) = alice
        .call(Method::POST, "/v1/compute/targets", Some(platform.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let (status, created) = sam
        .call(Method::POST, "/v1/compute/targets", Some(platform))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["scope"], "platform");
    assert_eq!(
        created["config"]["profile"], "slow",
        "staff see its settings"
    );
    assert_eq!(created["offers"], json!([]));
    let path = format!("/v1/compute/targets/{id}");
    let offers = format!("{path}/offers");

    // Offered to nobody: no workspace sees it, by list or by id.
    let sees = |list: Vec<Value>| list.iter().any(|t| t["id"] == id.as_str());
    assert!(!sees(targets(&mut alice, "all").await));
    let (status, _) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // …and only staff offer it.
    let (status, _) = alice
        .call(Method::POST, &offers, Some(json!({ "workspace": ws_a })))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // An offer names exactly one of a workspace and a plan, and a level the platform knows.
    for bad in [
        json!({}),
        json!({ "workspace": ws_a, "plan": "pro" }),
        json!({ "workspace": ws_a, "isolation_level": "airtight" }),
    ] {
        let (status, body) = sam.call(Method::POST, &offers, Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    // A dedicated offer: one workspace, nobody else.
    let (status, offered) = sam
        .call(
            Method::POST,
            &offers,
            Some(json!({ "workspace": ws_a, "isolation_level": "hardened" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{offered}");
    assert_eq!(offered["offers"].as_array().unwrap().len(), 1);
    assert_eq!(
        announced(pool, &ws_a, &id).await,
        1,
        "the workspace is told"
    );
    let list = targets(&mut alice, "platform").await;
    let mine = list.iter().find(|t| t["id"] == id.as_str()).unwrap();
    assert_eq!(mine["scope"], "platform");
    assert_eq!(mine["kind"], "fake");
    assert_eq!(mine["capabilities"]["exec"], true);
    assert_eq!(
        mine["offer"],
        json!({ "isolation_level": "hardened", "dedicated": true })
    );
    assert!(
        mine.get("config").is_none() && mine.get("offers").is_none(),
        "what is behind a platform target is not the workspace's to see: {mine}"
    );
    assert!(!sees(targets(&mut alice, "workspace").await));
    let (status, by_id) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{by_id}");
    assert!(by_id.get("config").is_none());
    // It is offered, not owned: the workspace cannot remove it.
    let (status, _) = alice.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // No other workspace sees a dedicated offer.
    assert!(!sees(targets(&mut bob, "all").await));
    let (status, _) = bob.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // An offer by plan reaches every workspace on it; the first workspace's is no longer the only
    // one, so it is no longer dedicated, and its own offer still decides its isolation level.
    let (status, body) = sam
        .call(Method::POST, &offers, Some(json!({ "plan": "hobby" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list = targets(&mut bob, "all").await;
    let theirs = list.iter().find(|t| t["id"] == id.as_str()).unwrap();
    assert_eq!(
        theirs["offer"],
        json!({ "isolation_level": "trusted", "dedicated": false })
    );
    let (_, mine) = alice.call(Method::GET, &path, None).await;
    assert_eq!(
        mine["offer"],
        json!({ "isolation_level": "hardened", "dedicated": false })
    );

    // Staff see the installation's platform targets with their offers; nobody else does.
    let all = targets(&mut sam, "installation").await;
    let row = all.iter().find(|t| t["id"] == id.as_str()).unwrap();
    assert_eq!(row["offers"].as_array().unwrap().len(), 2);
    let (status, _) = alice
        .call(Method::GET, "/v1/compute/targets?scope=installation", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Withdrawn: the plan's workspaces lose it, the named workspace keeps its own offer.
    let (status, body) = sam
        .call(Method::DELETE, &format!("{offers}?plan=hobby"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!sees(targets(&mut bob, "all").await));
    assert!(sees(targets(&mut alice, "all").await));

    // A workspace's own target is not offered: it is already its own.
    let (status, own) = sam
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "kubernetes", "name": "own-cluster" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{own}");
    let (status, body) = sam
        .call(
            Method::POST,
            &format!("/v1/compute/targets/{}/offers", own["id"].as_str().unwrap()),
            Some(json!({ "workspace": ws_a })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Removed by staff: the workspace it was offered to is told and no longer sees it.
    let told = announced(pool, &ws_a, &id).await;
    let (status, body) = sam.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(announced(pool, &ws_a, &id).await, told + 1);
    let (status, _) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A-H03-11, decision 6a: the servers of the platform service workspace are platform targets. A
/// workspace placed on one sees the target and nothing of the server behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_service_workspaces_servers_stay_out_of_sight() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let mut sam = staff(&app).await;
    let mut ops = app.sign_in(&unique("tops")).await;
    let ws_ops = team(&mut ops, &format!("Service {}", tag())).await;
    pro(&app, &mut ops).await;
    let mut alice = app.sign_in(&unique("tcust")).await;
    let ws_a = team(&mut alice, &format!("Customer {}", tag())).await;

    let (status, server) = ops
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": format!("cap-{}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    let server_id = server["id"].as_str().unwrap().to_owned();
    let target_id = format!("tgt_{}", &server_id[4..]);
    // What the sweep does for the workspace the installation names as its platform workspace
    // (`compute.platform_workspace`): its node targets have no workspace.
    sqlx::query(
        "UPDATE p_compute.targets SET workspace_id = NULL WHERE id = $1 AND workspace_id = $2",
    )
    .bind(&target_id)
    .bind(&ws_ops)
    .execute(pool)
    .await
    .unwrap();
    let path = format!("/v1/compute/targets/{target_id}");

    // Not offered: the customer sees nothing.
    let (status, _) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = sam
        .call(
            Method::POST,
            &format!("{path}/offers"),
            Some(json!({ "workspace": ws_a })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Offered: the customer sees the target, and nothing that names the server behind it.
    let (status, seen) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["kind"], "node");
    assert_eq!(seen["scope"], "platform");
    assert_eq!(seen["offer"]["dedicated"], true);
    assert!(
        !seen.to_string().contains(&server_id),
        "the server's id is not the customer's to see: {seen}"
    );
    // The server itself is the service workspace's: the customer cannot list or remove it.
    let (_, servers) = alice.call(Method::GET, "/v1/compute/servers", None).await;
    assert_eq!(servers, json!([]));
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/compute/servers/{server_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The control: the service workspace still runs its server, and staff see what is behind
    // the target.
    let (_, servers) = ops.call(Method::GET, "/v1/compute/servers", None).await;
    assert_eq!(servers.as_array().unwrap().len(), 1);
    let (_, full) = sam.call(Method::GET, &path, None).await;
    assert_eq!(full["config"]["server_id"], server_id.as_str());

    // When the customer's team is deleted, no offer names it any more.
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/teams/{ws_a}"), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    app.drain_consumers().await;
    let offers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_compute.target_offers WHERE workspace_id = $1")
            .bind(&ws_a)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(offers, 0);
    let (_, full) = sam.call(Method::GET, &path, None).await;
    assert_eq!(full["offers"], json!([]), "the capacity itself stays");
}

/// The directory lists a workspace's own targets (spec 080 / H59: a workspace's servers are
/// the places discovery can scan), by kind, and never another workspace's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_directory_lists_only_the_asking_workspaces_targets() {
    use ever_one_deploy_api::workload_target::{TargetDirectory, TargetDraft, TargetKind};

    let Some(app) = app().await else { return };
    let directory = app
        .assembled
        .composition
        .host
        .resources()
        .get::<TargetDirectory>()
        .unwrap();
    let mut alice = app.sign_in(&unique("tlist-a")).await;
    let mut bob = app.sign_in(&unique("tlist-b")).await;
    let a: ever_one_core::WorkspaceId = team(&mut alice, &format!("List A {}", tag()))
        .await
        .parse()
        .unwrap();
    let b: ever_one_core::WorkspaceId = team(&mut bob, &format!("List B {}", tag()))
        .await
        .parse()
        .unwrap();
    let mine = directory
        .create(TargetDraft::new(Some(a), TargetKind::Fake, "lab-a"))
        .await
        .unwrap();
    let theirs = directory
        .create(TargetDraft::new(Some(b), TargetKind::Fake, "lab-b"))
        .await
        .unwrap();
    let platform = directory
        .create(TargetDraft::new(
            None,
            TargetKind::Fake,
            format!("shared-{}", tag()),
        ))
        .await
        .unwrap();

    let listed = directory.list(a, None).await.unwrap();
    let ids: Vec<&str> = listed.iter().map(|t| t.row.id.as_str()).collect();
    assert_eq!(ids, vec![mine.as_str()], "its own target only");
    assert_eq!(listed[0].row.workspace, Some(a));
    assert!(!listed[0].linked, "a fake target has no agent");
    // Control: the other workspace's target is listed for it, and the platform's for neither.
    let others: Vec<String> = directory
        .list(b, None)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.row.id)
        .collect();
    assert_eq!(others, vec![theirs.clone()]);
    assert!(!others.contains(&platform));
    // By kind: a workspace without servers has no node targets.
    assert_eq!(
        directory.list(a, Some(TargetKind::Node)).await.unwrap(),
        [] as [ever_one_deploy_api::workload_target::ListedTarget; 0]
    );
    assert_eq!(
        directory
            .list(a, Some(TargetKind::Fake))
            .await
            .unwrap()
            .len(),
        1
    );
    // A removed target is not listed.
    directory.remove(&mine).await.unwrap();
    assert_eq!(
        directory.list(a, None).await.unwrap(),
        [] as [ever_one_deploy_api::workload_target::ListedTarget; 0]
    );
}
