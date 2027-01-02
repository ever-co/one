//! Discovery and adoption in place end to end (spec 080 / H59) on the assembled app, the fixture
//! source and real Postgres: scans of a place found → changed → gone → back, the skipped-probe
//! control, first-scan silence, tenancy, the limits, the scheduled scans and the retention job, and
//! adoption records that change nothing at the place.

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_discovery_api::inventory::{Item, Level, MAX_ITEMS, Note, ProbeReport, ProbeStatus};
use ever_one_discovery_api::{Inventory, SourceError, State};
use ever_one_plugin_discovery_fake::{Fake, Gate, Seen, Step, fixtures, shared};
use serde_json::{Value, json};

use super::{App, Client, app_alone, app_with, app_with_pool, join, unique};

const URL: &str = "http://localhost:8970";

/// The fixture source on, without its demo place; on-demand scans without the rate window.
fn quick() -> Value {
    json!({
        "discovery-fake": { "enabled": true, "places": [] },
        "discovery": { "on_demand_interval_seconds": 0 }
    })
}

fn fake() -> Fake {
    shared()
}

fn place(tag: &str) -> String {
    format!("{tag}-{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// A signed-in owner of a fresh team, and the team's id.
async fn owner(app: &App, tag: &str) -> (Client, WorkspaceId) {
    let mut client = app.sign_in(&unique(tag)).await;
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Discovery {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws = team["id"].as_str().unwrap().parse().unwrap();
    (client, ws)
}

async fn scan(client: &mut Client, place: &str) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "fixture", "source_id": place })),
        )
        .await
}

async fn scan_ok(client: &mut Client, place: &str) -> Value {
    let (status, body) = scan(client, place).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// Every item of `place` (following the pages), with `extra` query parameters.
async fn items(client: &mut Client, place: &str, extra: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut cursor = String::new();
    loop {
        let (status, body) = client
            .call(
                Method::GET,
                &format!("/v1/discovery/items?source=fixture:{place}&limit=500{extra}{cursor}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        out.extend(body["items"].as_array().unwrap().iter().cloned());
        match body["next"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => return out,
        }
    }
}

/// The signed-in account's id.
async fn alice_account(client: &mut Client) -> Value {
    let (status, me) = client.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    me["account"]["id"].clone()
}

fn by_key<'a>(items: &'a [Value], key: &str) -> Option<&'a Value> {
    items.iter().find(|i| i["key"] == key)
}

async fn item(client: &mut Client, id: &str) -> Value {
    let (status, body) = client
        .call(Method::GET, &format!("/v1/discovery/items/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The item events of a scan: `(item key, kind, changed, first_scan)`, sorted.
async fn events_of(app: &App, scan: &Value) -> Vec<(String, String, Vec<String>, bool)> {
    let rows: Vec<(String, String, Vec<String>, bool)> = sqlx::query_as(
        "SELECT i.key, e.kind, e.changed, e.first_scan FROM p_discovery.item_events e
           JOIN p_discovery.items i ON i.id = e.item_id
          WHERE e.scan_id = $1 ORDER BY i.key, e.kind",
    )
    .bind(scan["id"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    rows
}

/// The `discovery.*` events of a workspace's topic, in order: `(event type, data)`.
async fn outbox(app: &App, ws: WorkspaceId) -> Vec<(String, Value)> {
    sqlx::query_as("SELECT event_type, data FROM one_outbox WHERE topic = $1 ORDER BY seq")
        .bind(format!("discovery:{ws}"))
        .fetch_all(app.inspect())
        .await
        .unwrap()
}

/// The fields `discovery.scan.finished` carries (the plugin's allow-list).
const SCAN_EVENT_FIELDS: &[&str] = &[
    "id",
    "source_kind",
    "source_id",
    "status",
    "first_scan",
    "items",
    "found",
    "changed",
    "gone",
    "back",
    "events_omitted",
    "untold",
    "severity",
    "covers",
    "quiet",
    "error_reason",
    "finished_at",
    "workspace_id",
];

/// The fields `discovery.item.*` carry. Their team's id rides along, so a notice of one finds its
/// team, and so does whether it tells nobody (`first_look`, `quiet`).
const ITEM_EVENT_FIELDS: &[&str] = &[
    "id",
    "key",
    "kind",
    "name",
    "state",
    "class",
    "source_kind",
    "source_id",
    "scan",
    "changed",
    "first_scan",
    "first_look",
    "quiet",
    "workspace_id",
];

fn keys(object: &Value) -> Vec<String> {
    let mut keys: Vec<String> = object.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

fn sorted(fields: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = fields.iter().map(|f| (*f).to_owned()).collect();
    keys.sort();
    keys
}

fn has(events: &[(String, String, Vec<String>, bool)], key: &str, kind: &str) -> bool {
    events.iter().any(|e| e.0 == key && e.1 == kind)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scans_of_a_place_record_found_changed_gone_and_back() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "seq").await;
    let box_ = place("seq");
    fake().script(
        ws,
        &box_,
        "Shop box",
        vec![
            Step::Fixture("small-server"),
            Step::Fixture("small-server-changed"),
            Step::Fixture("small-server-cache-gone"),
            Step::Fixture("small-server-engine-skipped"),
            Step::Fixture("small-server-cache-gone"),
            Step::Fixture("small-server-changed"),
        ],
    );
    let total = fixtures::named("small-server").unwrap().items.len();

    // ── 1: the first scan records everything as found, and tells nobody ─────────────────────
    let first = scan_ok(&mut alice, &box_).await;
    assert_eq!(first["status"], "ok");
    assert_eq!(first["first_scan"], true);
    assert_eq!(first["found"], total);
    assert_eq!(first["items"], total);
    let events = events_of(&app, &first).await;
    assert_eq!(events.len(), total);
    assert!(events.iter().all(|e| e.1 == "found" && e.3), "{events:?}");
    let now = items(&mut alice, &box_, "").await;
    assert_eq!(now.len(), total);
    let codes = |item: &Value| {
        item["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["code"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert!(
        codes(by_key(&now, "unit:backup.service").unwrap()).contains(&"found.failed".into()),
        "a service that was already failing is marked found like this"
    );
    assert!(
        !codes(by_key(&now, "unit:nginx.service").unwrap()).contains(&"found.failed".into()),
        "control: a running one is not"
    );
    let published = outbox(&app, ws).await;
    let item_events: Vec<&Value> = published
        .iter()
        .filter(|(t, _)| t.starts_with("discovery.item."))
        .map(|(_, d)| d)
        .collect();
    assert_eq!(item_events.len(), total, "one event per item found");
    assert!(item_events.iter().all(|d| d["first_scan"] == true));
    let finished = published
        .iter()
        .find(|(t, _)| t == "discovery.scan.finished")
        .unwrap();
    assert_eq!(finished.1["first_scan"], true);
    // The event carries exactly the allow-list (counts, never facts); the scan itself does have
    // its probe reports (the control: the field exists to be left out).
    assert_eq!(keys(&finished.1), sorted(SCAN_EVENT_FIELDS));
    assert!(first["probes"].as_array().is_some_and(|p| !p.is_empty()));

    // ── 2: a newer image and a new container ────────────────────────────────────────────────
    let second = scan_ok(&mut alice, &box_).await;
    assert_eq!(second["first_scan"], false);
    assert_eq!(second["found"], 1);
    let events = events_of(&app, &second).await;
    assert!(has(&events, "container:shop-worker-1", "found"));
    let app_change = events
        .iter()
        .find(|e| e.0 == "container:shop-app-1")
        .unwrap();
    assert_eq!(app_change.1, "changed");
    assert_eq!(
        app_change.2,
        vec!["image", "role"],
        "the facts that changed, by name"
    );
    assert!(!app_change.3, "a later scan is not a first look");
    assert!(
        !events.iter().any(|e| e.0 == "unit:nginx.service"),
        "control: what did not change records nothing"
    );
    let changed_event = outbox(&app, ws)
        .await
        .into_iter()
        .find(|(t, d)| t == "discovery.item.changed" && d["key"] == "container:shop-app-1")
        .unwrap();
    assert_eq!(changed_event.1["changed"], json!(["image", "role"]));
    assert_eq!(changed_event.1["first_scan"], false);
    // Exactly the allow-list, never an item's facts (which the item itself has: the control).
    assert_eq!(keys(&changed_event.1), sorted(ITEM_EVENT_FIELDS));
    let app_item = by_key(&items(&mut alice, &box_, "").await, "container:shop-app-1")
        .unwrap()
        .clone();
    assert!(app_item["attrs"]["image"].is_string());

    // ── 3: the cache is missing once: not gone yet ──────────────────────────────────────────
    let third = scan_ok(&mut alice, &box_).await;
    assert_eq!(third["gone"], 0);
    let now = items(&mut alice, &box_, "").await;
    let cache = by_key(&now, "container:shop-cache-1").unwrap();
    assert_eq!(cache["missed"], 1);
    assert!(cache["gone_at"].is_null());

    // ── 4: the engine's probe is skipped: its items never age (the control) ─────────────────
    let fourth = scan_ok(&mut alice, &box_).await;
    assert_eq!(fourth["status"], "ok", "a skipped probe is normal");
    let events = events_of(&app, &fourth).await;
    assert!(
        has(&events, "listener:tcp/127.0.0.1:6379", "gone"),
        "the listeners probe ran ok twice without the cache's port: gone"
    );
    assert!(
        !has(&events, "container:shop-cache-1", "gone"),
        "the engine's probe was skipped: its container is not gone"
    );
    let now = items(&mut alice, &box_, "").await;
    let cache = by_key(&now, "container:shop-cache-1").unwrap();
    assert_eq!(cache["missed"], 1, "a skipped probe does not age its items");
    assert!(by_key(&now, "container:shop-app-1").is_some());
    assert!(
        by_key(&now, "listener:tcp/127.0.0.1:6379").is_none(),
        "gone is hidden"
    );

    // ── 5: the engine ran ok again and the cache is still missing: gone ─────────────────────
    let fifth = scan_ok(&mut alice, &box_).await;
    assert_eq!(fifth["gone"], 1);
    assert!(has(
        &events_of(&app, &fifth).await,
        "container:shop-cache-1",
        "gone"
    ));
    let present = items(&mut alice, &box_, "").await;
    assert!(by_key(&present, "container:shop-cache-1").is_none());
    let gone = items(&mut alice, &box_, "&gone=true").await;
    let cache = by_key(&gone, "container:shop-cache-1").unwrap().clone();
    assert!(cache["gone_at"].is_string());
    assert_eq!(gone.len(), 2, "the cache and its port");

    // ── 6: both come back under the same ids ────────────────────────────────────────────────
    let sixth = scan_ok(&mut alice, &box_).await;
    assert_eq!(sixth["back"], 2);
    let events = events_of(&app, &sixth).await;
    assert!(has(&events, "container:shop-cache-1", "back"));
    assert!(has(&events, "listener:tcp/127.0.0.1:6379", "back"));
    let detail = item(&mut alice, cache["id"].as_str().unwrap()).await;
    assert!(detail["gone_at"].is_null());
    let history: Vec<&str> = detail["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(history, vec!["back", "gone", "found"], "newest first");

    // Every scan is listed, newest first, and audited.
    let (status, list) = alice
        .call(
            Method::GET,
            &format!("/v1/discovery/scans?source=fixture:{box_}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["scans"].as_array().unwrap().len(), 6);
    assert_eq!(list["scans"][0]["id"], sixth["id"]);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE workspace_id = $1 AND action = 'discovery.scan'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_workspaces_place_scan_item_and_adoption_are_not_found() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "tenant-a").await;
    let (mut bob, _) = owner(&app, "tenant-b").await;
    let box_ = place("tenant");
    fake().script(ws, &box_, "A's box", vec![Step::Fixture("small-server")]);

    // Controls first: alice reaches everything of hers.
    let first = scan_ok(&mut alice, &box_).await;
    let mine = items(&mut alice, &box_, "").await;
    let stack = by_key(&mine, "stack:shop").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let scan_id = first["id"].as_str().unwrap().to_owned();
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/discovery/scans/{scan_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, adopted) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let adoption = adopted["adoptions"][0]["id"].as_str().unwrap().to_owned();
    let calls = fake().calls(ws, &box_);

    // Bob, in his own team, reaches none of it.
    let (status, body) = scan(&mut bob, &box_).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(fake().calls(ws, &box_), calls, "nothing reached the place");
    for path in [
        format!("/v1/discovery/scans/{scan_id}"),
        format!("/v1/discovery/items/{stack}"),
    ] {
        let (status, body) = bob.call(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }
    assert_eq!(
        items(&mut bob, &box_, "").await,
        [] as [serde_json::Value; 0]
    );
    let (_, scans) = bob.call(Method::GET, "/v1/discovery/scans", None).await;
    assert!(scans["scans"].as_array().unwrap().is_empty(), "{scans}");
    let (_, theirs) = bob.call(Method::GET, "/v1/discovery/adoptions", None).await;
    assert!(
        theirs["adoptions"].as_array().unwrap().is_empty(),
        "{theirs}"
    );
    let (_, hers) = alice
        .call(Method::GET, "/v1/discovery/adoptions", None)
        .await;
    assert_eq!(
        hers["adoptions"][0]["id"],
        adoption.as_str(),
        "control: {hers}"
    );
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = bob
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{adoption}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Nor does a scan of it leave a record behind in his team.
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_discovery.scans WHERE source_id = $1")
            .bind(&box_)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(left, 1, "alice's scan only");

    // Alice's adoption is untouched; she can release it.
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{adoption}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// `inventory` with one more item.
fn with(inventory: Inventory, extra: Item) -> Inventory {
    let mut items = inventory.items;
    items.push(extra);
    Inventory::assemble(
        inventory.scanned_at_ms,
        inventory.took_ms,
        inventory.probes,
        items,
    )
}

/// The plan applies the predicate a server's agent applies to its alias map, so what the agent
/// never acts on (a part of the host itself, a part of the system, what Ever One manages) is
/// refused up front, with the reason in words, and cannot be adopted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_place_never_acts_on_is_refused_by_the_plan_up_front() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "admit").await;
    let box_ = place("admit");
    let mut proxy = Item::new("container", "kube-proxy", "kube-proxy");
    proxy.role = Some(ever_one_discovery_api::inventory::Role {
        class: "system".into(),
        product: None,
        version: None,
        confidence: 90,
    });
    let inventory = with(
        with(
            fixtures::named("small-server").unwrap(),
            Item::new("unit", "sshd.service", "sshd"),
        ),
        proxy,
    );
    fake().script(
        ws,
        &box_,
        "Admit box",
        vec![Step::Inventory(Box::new(inventory))],
    );
    scan_ok(&mut alice, &box_).await;
    let all = items(&mut alice, &box_, "").await;
    // Every surface reads it from the item itself, in the plan's words.
    let refusal = |key: &str| by_key(&all, key).unwrap()["refusal"].clone();
    assert_eq!(refusal("unit:sshd.service")["reason"], "protected");
    assert_eq!(
        refusal("container:kube-proxy")["reason"],
        "part_of_the_system"
    );
    assert!(refusal("unit:nginx.service").is_null());
    let id = |key: &str| {
        by_key(&all, key).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (sshd, proxy, nginx) = (
        id("unit:sshd.service"),
        id("container:kube-proxy"),
        id("unit:nginx.service"),
    );
    let (status, plan) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [sshd, proxy, nginx] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    // Control: a person's service is planned.
    let planned: Vec<&str> = plan["plans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["item"].as_str().unwrap())
        .collect();
    assert_eq!(planned, ["unit:nginx.service"], "{plan}");
    let refused: Vec<(&str, &str)> = plan["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["item"].as_str().unwrap(), r["reason"].as_str().unwrap()))
        .collect();
    assert_eq!(
        refused,
        [
            ("unit:sshd.service", "protected"),
            ("container:kube-proxy", "part_of_the_system"),
        ],
        "{plan}"
    );
    assert!(
        plan["refused"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("never operated"),
        "{plan}"
    );
    assert_eq!(plan["refused"][1]["detail"], "it is a part of the system");
    for item in [&sshd, &proxy] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/discovery/adoptions",
                Some(json!({ "items": [item] })),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["reason"], "adoption_refused");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adoption_is_a_record_that_changes_nothing_survives_rescans_and_keeps_its_history() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "adopt").await;
    let box_ = place("adopt");
    let mystery = || Item::new("mystery.thing", "x", "x");
    let step =
        |name: &str| Step::Inventory(Box::new(with(fixtures::named(name).unwrap(), mystery())));
    fake().script(
        ws,
        &box_,
        "Shop box",
        vec![step("small-server"), step("small-server-cache-gone")],
    );
    for _ in 0..3 {
        scan_ok(&mut alice, &box_).await;
    }
    let all = [
        items(&mut alice, &box_, "").await,
        items(&mut alice, &box_, "&gone=true").await,
    ]
    .concat();
    let id = |key: &str| {
        by_key(&all, key).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (stack, nginx, listener, unknown, cache) = (
        id("stack:shop"),
        id("unit:nginx.service"),
        id("listener:tcp/*:443"),
        id("mystery.thing:x"),
        id("container:shop-cache-1"),
    );
    let calls = fake().calls(ws, &box_);

    // ── the plan: verbs this source can carry out, what comes along, what cannot be adopted ──
    let (status, plan) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [stack, nginx, listener, unknown, cache] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let plans = plan["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 2, "{plan}");
    let stack_plan = &plans[0];
    assert_eq!(stack_plan["item"], "stack:shop");
    assert_eq!(stack_plan["effect"], "none");
    assert_eq!(stack_plan["changes_at_place"], "nothing");
    assert_eq!(
        stack_plan["verbs"],
        json!(["status", "logs", "start", "stop", "restart"])
    );
    assert_eq!(stack_plan["missing"], json!([]));
    // The kind's verbs the source cannot carry out are named, with why.
    let nginx_plan = &plans[1];
    assert_eq!(nginx_plan["item"], "unit:nginx.service");
    assert_eq!(
        nginx_plan["verbs"],
        json!(["status", "logs", "start", "stop", "restart"])
    );
    assert_eq!(
        nginx_plan["missing"],
        json!([{ "verb": "reload", "why": "source_cannot" }])
    );
    assert_eq!(
        stack_plan["includes"],
        json!([
            "container:shop-app-1",
            "container:shop-db-1",
            "container:shop-worker-1"
        ]),
        "the stack's present containers come with it (the gone cache does not)"
    );
    let refused: Vec<(String, String)> = plan["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["item"].as_str().unwrap().into(),
                r["reason"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        refused,
        vec![
            ("listener:tcp/*:443".into(), "not_adoptable".into()),
            ("mystery.thing:x".into(), "kind_unknown".into()),
            ("container:shop-cache-1".into(), "item_gone".into()),
        ]
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack, listener] })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "adoption_refused");

    // ── adopt (the plan the person saw): records only ───────────────────────────────────────
    let (_, two) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [stack, nginx] })),
        )
        .await;
    let (status, adopted) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack, nginx], "digest": two["digest"],
                         "names": { nginx.clone(): "edge proxy" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let adoptions = adopted["adoptions"].as_array().unwrap();
    assert_eq!(adoptions.len(), 2);
    // Each became an `adopted` resource; its id is the object's name at the place.
    assert!(adoptions.iter().all(|a| {
        a["effect"] == "none"
            && a["resource"]
                .as_str()
                .is_some_and(|r| r.starts_with("res_"))
    }));
    let resource_of = |i: usize| adoptions[i]["resource"].as_str().unwrap().to_owned();
    assert_eq!(adoptions[1]["name"], "edge proxy");
    let stack_adoption = adoptions[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        fake().calls(ws, &box_),
        calls,
        "planning and adopting change nothing at the place: no scan, no verb"
    );
    // The place is only handed its alias map (in the background): both adoptions, under the
    // first one's plan.
    let seen = until_seen(ws, &box_, 1).await;
    let [Seen::Aliases { map, plan, .. }] = seen.as_slice() else {
        panic!("one alias map and nothing else: {seen:?}");
    };
    assert_eq!(plan, &stack_adoption);
    let mut entries: Vec<(&str, &str, &str)> = map
        .aliases
        .iter()
        .map(|a| (a.kind.as_str(), a.native.as_str(), a.resource.as_str()))
        .collect();
    entries.sort_unstable();
    assert_eq!(
        entries,
        vec![
            ("stack", "shop", resource_of(0).as_str()),
            ("unit", "nginx.service", resource_of(1).as_str()),
        ]
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "adopted twice: {body}");
    assert!(body["detail"].as_str().unwrap().contains("already_adopted"));
    let adopted_now = items(&mut alice, &box_, "&adopted=true").await;
    let keys: Vec<&str> = adopted_now
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        vec![
            "container:shop-app-1",
            "container:shop-db-1",
            "container:shop-worker-1",
            "stack:shop",
            "unit:nginx.service"
        ]
    );
    assert_eq!(
        by_key(&adopted_now, "container:shop-app-1").unwrap()["adoption"]["via"],
        "includes"
    );

    // ── a rescan keeps the adoption (it is keyed by place and item key) ────────────────────
    scan_ok(&mut alice, &box_).await;
    let detail = item(&mut alice, &stack).await;
    assert_eq!(detail["adopted"], true);
    assert_eq!(detail["adoption"]["id"], stack_adoption.as_str());

    // ── release: the record ends, the history stays ─────────────────────────────────────────
    let (status, released) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{stack_adoption}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["active"], false);
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{stack_adoption}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "already_released");
    // The workspace's adoptions: the one in force by default, the released one when asked for.
    let listed = |body: &Value| -> Vec<String> {
        body["adoptions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let (status, active) = alice
        .call(
            Method::GET,
            &format!("/v1/discovery/adoptions?source=fixture:{box_}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(listed(&active), vec!["edge proxy"]);
    assert_eq!(
        active["adoptions"][0]["adopted_by"],
        alice_account(&mut alice).await
    );
    let (_, gone) = alice
        .call(Method::GET, "/v1/discovery/adoptions?active=false", None)
        .await;
    assert_eq!(listed(&gone), vec!["shop"]);
    assert_eq!(gone["adoptions"][0]["id"], stack_adoption.as_str());
    let detail = item(&mut alice, &stack).await;
    assert_eq!(detail["adopted"], false);
    let history = detail["adoptions"].as_array().unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0]["released_at"].is_string());
    let kinds: Vec<String> = outbox(&app, ws)
        .await
        .into_iter()
        .map(|(t, _)| t)
        .filter(|t| t == "discovery.adopted" || t == "discovery.released")
        .collect();
    assert_eq!(
        kinds,
        vec![
            "discovery.adopted",
            "discovery.adopted",
            "discovery.released"
        ]
    );
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit WHERE workspace_id = $1
            AND action IN ('discovery.adopt', 'discovery.release') ORDER BY at",
    )
    .bind(ws.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, vec!["discovery.adopt", "discovery.release"]);
    assert_eq!(fake().calls(ws, &box_), calls + 1, "the rescan only");

    // ── a plan that changed is not applied ──────────────────────────────────────────────────
    let (_, before) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [stack] })),
        )
        .await;
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await; // the cache is back: the stack's includes change
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack], "digest": before["digest"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "plan_changed");
    let (_, after) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_ne!(after["digest"], before["digest"]);
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack], "digest": after["digest"] })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "control: the fresh plan applies: {body}"
    );

    // ── the adoptions list in pages of one: every adoption once, ties on the time included ──
    // Three more adopted in one request share one `adopted_at` (one transaction): the cursor
    // must order them by id as well.
    let more = [
        id("site:nginx/shop.example.com/443"),
        id("schedule:cron/root/0"),
        id("unit:backup.service"),
    ];
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": more })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut seen: Vec<String> = Vec::new();
    let mut cursor = String::new();
    let mut pages = 0;
    loop {
        let (status, page) = alice
            .call(
                Method::GET,
                &format!("/v1/discovery/adoptions?limit=1{cursor}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        pages += 1;
        assert!(pages <= 10, "the cursor never ends: {page}");
        let rows = page["adoptions"].as_array().unwrap();
        assert!(rows.len() <= 1, "{page}");
        seen.extend(rows.iter().map(|a| a["id"].as_str().unwrap().to_owned()));
        match page["next"].as_str() {
            Some(next) => cursor = format!("&cursor={}", urlencoding(next)),
            None => break,
        }
    }
    let (_, whole) = alice
        .call(Method::GET, "/v1/discovery/adoptions?limit=500", None)
        .await;
    let all_ids: Vec<String> = whole["adoptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        all_ids.len(),
        5,
        "edge proxy, the stack again, and three: {whole}"
    );
    assert_eq!(
        seen, all_ids,
        "pages of one give the same list, in the same order"
    );
    let unique: std::collections::BTreeSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "no adoption twice");
}

/// A cursor as a query value (the list's cursors are URL-safe today; this keeps the test honest
/// if one ever is not).
fn urlencoding(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_limits_hold_and_a_source_refusal_is_a_problem_document() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "limits").await;

    // ── 5,000 items is the most an inventory carries ────────────────────────────────────────
    let unit = |n: usize| Item::new("unit", &format!("u{n:05}.service"), format!("u{n}"));
    let big = place("big");
    let too_many = Inventory {
        schema: 1,
        scanned_at_ms: 0,
        took_ms: 0,
        probes: Vec::new(),
        items: (0..=MAX_ITEMS).map(unit).collect(),
        truncated: false,
        in_place: None,
        unchanged: false,
    };
    let most = Inventory::assemble(0, 0, Vec::new(), (0..MAX_ITEMS).map(unit).collect());
    fake().script(
        ws,
        &big,
        "Big box",
        vec![
            Step::Inventory(Box::new(too_many)),
            Step::Inventory(Box::new(most)),
        ],
    );
    let (status, body) = scan(&mut alice, &big).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["reason"], "inventory_too_large");
    let scanned = scan_ok(&mut alice, &big).await;
    assert_eq!(
        scanned["items"], MAX_ITEMS,
        "control: exactly the limit is stored"
    );
    let finished = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, _)| t == "discovery.scan.finished")
        .map(|(_, d)| d)
        .collect::<Vec<_>>();
    assert_eq!(finished[0]["status"], "failed");
    assert_eq!(finished[0]["error_reason"], "inventory_too_large");
    assert_eq!(
        finished[1]["events_omitted"],
        MAX_ITEMS - 200,
        "item events beyond the cap stay in the table"
    );
    // Every page once: 5,000 items in pages of 500.
    let all = items(&mut alice, &big, "").await;
    assert_eq!(all.len(), MAX_ITEMS);
    let mut ids: Vec<&str> = all.iter().map(|i| i["id"].as_str().unwrap()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), MAX_ITEMS, "no item twice across pages");
    let (status, page) = alice
        .call(
            Method::GET,
            &format!("/v1/discovery/items?source=fixture:{big}&limit=2"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert!(page["next"].is_string());
    let (status, _) = alice
        .call(Method::GET, "/v1/discovery/items?limit=501", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // ── 200 items per plan or adoption ──────────────────────────────────────────────────────
    let chosen: Vec<&str> = ids.iter().take(201).copied().collect();
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": chosen })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": chosen[..200] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "control: 200 is fine: {body}");
    assert_eq!(body["plans"].as_array().unwrap().len(), 200);

    // ── a source's refusals ─────────────────────────────────────────────────────────────────
    let flaky = place("flaky");
    let bad = Inventory::assemble(0, 0, Vec::new(), vec![Item::new("unit", "a.service", "a")]);
    let mut bad = bad;
    bad.items[0].key = "other:a.service".into();
    fake().script(
        ws,
        &flaky,
        "Flaky box",
        vec![
            Step::Fail(SourceError::Offline("the agent is not connected".into())),
            Step::Fail(SourceError::Unsupported("too old".into())),
            Step::Fail(SourceError::Invalid("not an inventory".into())),
            Step::Inventory(Box::new(bad)),
            Step::Fail(SourceError::NotFound),
        ],
    );
    for (want, reason, retryable) in [
        (StatusCode::SERVICE_UNAVAILABLE, "source_offline", true),
        (StatusCode::NOT_IMPLEMENTED, "source_unsupported", false),
        (StatusCode::UNPROCESSABLE_ENTITY, "source_invalid", false),
        (StatusCode::UNPROCESSABLE_ENTITY, "inventory_invalid", false),
    ] {
        let (status, body) = scan(&mut alice, &flaky).await;
        assert_eq!(status, want, "{body}");
        assert_eq!(body["reason"], reason);
        assert_eq!(body["retryable"], retryable);
    }
    let (status, _) = scan(&mut alice, &flaky).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, failed) = alice
        .call(
            Method::GET,
            &format!("/v1/discovery/scans?source=fixture:{flaky}&status=failed"),
            None,
        )
        .await;
    let reasons: Vec<&str> = failed["scans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["error"]["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        vec![
            "inventory_invalid",
            "source_invalid",
            "source_unsupported",
            "source_offline"
        ],
        "every failed scan is recorded; \"no such place\" leaves none"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_on_demand_scan_per_place_every_ten_seconds() {
    // The default window.
    let Some(app) = app_with(
        URL,
        json!({ "discovery-fake": { "enabled": true, "places": [] } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, ws) = owner(&app, "rate").await;
    let box_ = place("rate");
    let other = place("rate-other");
    fake().script(ws, &box_, "Box", vec![Step::Fixture("small-server")]);
    fake().script(ws, &other, "Other", vec![Step::Fixture("empty")]);
    scan_ok(&mut alice, &box_).await;
    let (status, body) = scan(&mut alice, &box_).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["reason"], "scan_rate_limited");
    assert_eq!(body["retryable"], true);
    assert_eq!(
        fake().calls(ws, &box_),
        1,
        "the refused scan never reached the place"
    );
    // Control: the window is per place.
    scan_ok(&mut alice, &other).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_scans_take_the_places_that_are_due_and_retention_trims() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "sweep").await;
    let (due, running, offline) = (place("due"), place("running"), place("offline"));
    for p in [&due, &running, &offline] {
        fake().script(ws, p, "Box", vec![Step::Fixture("small-server")]);
    }
    fake().set_online(ws, &offline, false);
    let sweep = |app: &App| {
        let handler = app.jobs.handler("discovery.scan_due").unwrap();
        let payload = json!({ "workspace": ws.to_string() });
        async move {
            let outcome = handler.run(payload).await;
            assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
        }
    };
    // A workspace that never used discovery is not swept; this one has now.
    scan_ok(&mut alice, &due).await;
    sqlx::query(
        "INSERT INTO p_discovery.scans (id, workspace_id, source_kind, source_id, requested_by)
         VALUES ($1, $2, 'fixture', $3, 'schedule')",
    )
    .bind(format!("scn_{}", ulid::Ulid::new()))
    .bind(ws.to_string())
    .bind(&running)
    .execute(app.inspect())
    .await
    .unwrap();

    sweep(&app).await;
    assert_eq!(fake().calls(ws, &due), 1, "scanned just now: not due");
    assert_eq!(fake().calls(ws, &running), 0, "a scan of it runs: skipped");
    assert_eq!(fake().calls(ws, &offline), 0, "listed offline: skipped");

    sqlx::query(
        "UPDATE p_discovery.scans SET started_at = now() - interval '20 minutes',
                status = CASE WHEN status = 'running' THEN 'failed' ELSE status END
          WHERE workspace_id = $1",
    )
    .bind(ws.to_string())
    .execute(app.inspect())
    .await
    .unwrap();
    sweep(&app).await;
    assert_eq!(
        fake().calls(ws, &due),
        2,
        "older than the period: scanned again"
    );
    assert_eq!(fake().calls(ws, &running), 1, "no longer running: scanned");
    assert_eq!(fake().calls(ws, &offline), 0);
    let (_, list) = alice
        .call(
            Method::GET,
            &format!("/v1/discovery/scans?source=fixture:{due}"),
            None,
        )
        .await;
    assert_eq!(list["scans"][0]["requested_by"], "schedule");
    assert_eq!(list["scans"][0]["status"], "ok");
    let actor: Value = sqlx::query_scalar(
        "SELECT actor FROM one_audit WHERE workspace_id = $1 AND action = 'discovery.scan'
          ORDER BY at DESC LIMIT 1",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        actor["kind"], "system",
        "a scheduled scan is the platform's"
    );

    // ── retention ───────────────────────────────────────────────────────────────────────────
    let pool = app.inspect();
    let many = place("many");
    for n in 0..35 {
        sqlx::query(
            "INSERT INTO p_discovery.scans (id, workspace_id, source_kind, source_id, requested_by,
                                            status, started_at)
             VALUES ($1, $2, 'fixture', $3, 'schedule', 'ok', now() - make_interval(mins => $4))",
        )
        .bind(format!("scn_{}", ulid::Ulid::new()))
        .bind(ws.to_string())
        .bind(&many)
        .bind(n)
        .execute(pool)
        .await
        .unwrap();
    }
    let abandoned = format!("scn_{}", ulid::Ulid::new());
    sqlx::query(
        "INSERT INTO p_discovery.scans (id, workspace_id, source_kind, source_id, requested_by,
                                        started_at)
         VALUES ($1, $2, 'fixture', 'dead', 'schedule', now() - interval '10 minutes')",
    )
    .bind(&abandoned)
    .bind(ws.to_string())
    .execute(pool)
    .await
    .unwrap();
    // The minute's sweep (not the daily job) closes a scan a dead process left running.
    sweep(&app).await;
    let status: String = sqlx::query_scalar("SELECT status FROM p_discovery.scans WHERE id = $1")
        .bind(&abandoned)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        status, "failed",
        "a scan a dead process left running is closed"
    );
    let present = items(&mut alice, &due, "").await;
    let id = |key: &str| {
        by_key(&present, key).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (old_gone, adopted_gone, recent_gone) = (
        id("unit:backup.service"),
        id("unit:nginx.service"),
        id("schedule:cron/root/0"),
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [adopted_gone] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (item, days) in [(&old_gone, 31), (&adopted_gone, 31), (&recent_gone, 5)] {
        sqlx::query(
            "UPDATE p_discovery.items SET gone_at = now() - make_interval(days => $2) WHERE id = $1",
        )
        .bind(item)
        .bind(days)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "UPDATE p_discovery.item_events SET at = now() - interval '91 days'
          WHERE item_id = $1",
    )
    .bind(&recent_gone)
    .execute(pool)
    .await
    .unwrap();

    let outcome = app
        .jobs
        .handler("discovery.retention")
        .unwrap()
        .run(json!({}))
        .await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));

    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_discovery.scans WHERE workspace_id = $1 AND source_id = $2",
    )
    .bind(ws.to_string())
    .bind(&many)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, 30, "the newest 30 scans of a place are kept");
    let exists = |id: String| async move {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM p_discovery.items WHERE id = $1)",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert!(
        !exists(old_gone).await,
        "gone 31 days, never adopted: removed"
    );
    assert!(exists(adopted_gone).await, "control: an adopted item stays");
    assert!(
        exists(recent_gone.clone()).await,
        "control: gone 5 days stays"
    );
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_discovery.item_events WHERE item_id = $1")
            .bind(&recent_gone)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(events, 0, "events older than 90 days are removed");
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_discovery.item_events e JOIN p_discovery.items i ON i.id = e.item_id
          WHERE i.workspace_id = $1 AND i.source_id = $2",
    )
    .bind(ws.to_string())
    .bind(&due)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(others > 0, "control: recent events stay");
}

/// `POST /v1/discovery/adoptions/{id}/actions` with `verb` (and `args`).
async fn act(client: &mut Client, adoption: &str, body: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/discovery/adoptions/{adoption}/actions"),
            Some(body),
        )
        .await
}

/// What `place` was asked beyond scans, once it has been asked at least `n` things (alias maps
/// are handed over in the background after an adoption or a release).
async fn until_seen(ws: WorkspaceId, place: &str, n: usize) -> Vec<Seen> {
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    loop {
        let seen = fake().seen(ws, place);
        if seen.len() >= n {
            return seen;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{place} was asked {} things, not {n}: {seen:?}",
            seen.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A second client of the same session, for two requests at once.
fn twin(client: &Client) -> Client {
    Client {
        router: client.router.clone(),
        cookies: client.cookies.clone(),
        bearer: client.bearer.clone(),
        csrf: client.csrf,
        ip: client.ip.clone(),
    }
}

/// The verbs of `seen` the place was asked to carry out, in order.
fn acts(seen: &[Seen]) -> Vec<ever_one_discovery_api::Action> {
    seen.iter()
        .filter_map(|s| match s {
            Seen::Act(a) => Some(a.clone()),
            Seen::Aliases { .. } => None,
        })
        .collect()
}

/// H59 (A-H59-7, A-H59-9): an adopted item answers the verbs its adoption recorded, at its place,
/// on exactly that object, after the place was handed the whole alias map; with who asked and the
/// plan; audited; refused for another workspace (404), a verb not recorded (422), a member without
/// `discovery:operate` on a changing verb (403), a released adoption (404); an offline place is a
/// retryable 503.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adopted_item_answers_its_verbs_in_place_and_nothing_else_does() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "act").await;
    let (mut bob, _) = owner(&app, "act-other").await;
    let box_ = place("act");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let found = items(&mut alice, &box_, "").await;
    let id = |key: &str| {
        by_key(&found, key).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (status, adopted) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [id("stack:shop"), id("unit:nginx.service")] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let stack = adopted["adoptions"][0]["id"].as_str().unwrap().to_owned();
    let nginx = adopted["adoptions"][1]["id"].as_str().unwrap().to_owned();
    // The names the place knows them by: their `adopted` resources.
    let stack_resource = adopted["adoptions"][0]["resource"]
        .as_str()
        .unwrap()
        .to_owned();
    let nginx_resource = adopted["adoptions"][1]["resource"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        adopted["adoptions"][0]["verbs"],
        json!(["status", "logs", "start", "stop", "restart"]),
        "what the fixture source says it can do for a stack"
    );
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();

    // ── restart: the whole map first, then the verb, with who asked and the plan ────────────
    // (The adoption's own hand-over runs in the background: wait for it first.)
    let before = until_seen(ws, &box_, 1).await.len();
    let (status, body) = act(&mut alice, &stack, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({ "state": "running" }),
        "the place's own answer"
    );
    let seen = fake().seen(ws, &box_);
    let [
        Seen::Aliases {
            map,
            plan,
            principal,
        },
        Seen::Act(restart),
    ] = &seen[before..]
    else {
        panic!("the map, then the verb: {seen:?}");
    };
    assert_eq!(plan, &stack, "the adoption stands for the plan for now");
    assert_eq!(
        principal.as_deref(),
        Some(account.as_str()),
        "who caused the map"
    );
    assert_eq!(map.len(), 2, "every adoption of the place");
    assert!(map.lookup(&stack_resource).is_some() && map.lookup(&nginx_resource).is_some());
    assert!(
        map.lookup(&stack).is_none(),
        "the resource names it now, not the adoption"
    );
    assert_eq!(restart.item, "stack:shop");
    assert_eq!(restart.verb, ever_one_discovery_api::Verb::Restart);
    assert_eq!(
        restart.resource, stack_resource,
        "the place's name for the object"
    );
    assert_eq!(restart.principal.as_deref(), Some(account.as_str()));
    assert_eq!(restart.plan.as_deref(), Some(stack.as_str()));

    // ── stop: the next scan reports it; status and logs read it ─────────────────────────────
    let (status, body) = act(&mut alice, &stack, json!({ "verb": "stop" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "stopped");
    let (status, body) = act(&mut alice, &stack, json!({ "verb": "status" })).await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::OK, &json!("stopped"))
    );
    let (status, logs) = act(
        &mut alice,
        &stack,
        json!({ "verb": "logs", "args": { "lines": 1 } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    assert_eq!(logs["lines"], json!(["fixture log of stack:shop"]));
    scan_ok(&mut alice, &box_).await;
    let now = items(&mut alice, &box_, "").await;
    assert_eq!(by_key(&now, "stack:shop").unwrap()["state"], "stopped");
    assert_eq!(
        by_key(&now, "unit:nginx.service").unwrap()["state"],
        "running",
        "control: only the adopted object changed"
    );

    // ── a verb the adoption did not record is refused before the place is asked ─────────────
    let asked = acts(&fake().seen(ws, &box_)).len();
    let (status, body) = act(&mut alice, &nginx, json!({ "verb": "reload" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "verb_unavailable");
    assert!(body["detail"].as_str().unwrap().contains("reload"));
    assert_eq!(acts(&fake().seen(ws, &box_)).len(), asked);
    let (status, body) = act(&mut alice, &nginx, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::OK, "control: a recorded verb: {body}");
    let (status, _) = act(&mut alice, &nginx, json!({ "verb": "delete" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "not a verb");

    // ── another workspace: 404, and nothing reaches the place ───────────────────────────────
    let calls = fake().calls(ws, &box_);
    let (status, body) = act(&mut bob, &stack, json!({ "verb": "status" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _) = act(&mut bob, &stack, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(fake().calls(ws, &box_), calls);

    // ── a member reads, but does not operate ────────────────────────────────────────────────
    let mut mia = super::join(&app, &mut alice, &unique("act-member"), "member").await;
    let (status, body) = act(&mut mia, &stack, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(fake().calls(ws, &box_), calls, "a refused verb never runs");
    let (status, body) = act(&mut mia, &stack, json!({ "verb": "status" })).await;
    assert_eq!(status, StatusCode::OK, "control: status is a read: {body}");

    // ── an offline place: retryable ─────────────────────────────────────────────────────────
    fake().refuse_acts(
        ws,
        &box_,
        Some(SourceError::Offline("the agent is not connected".into())),
    );
    let (status, body) = act(&mut alice, &nginx, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["reason"], "source_offline");
    assert_eq!(body["retryable"], true);
    fake().refuse_acts(ws, &box_, None);

    // ── release: the next map no longer names it, and it answers nothing ────────────────────
    let handed = fake().seen(ws, &box_).len();
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{stack}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Some(Seen::Aliases { map, .. }) = until_seen(ws, &box_, handed + 1).await.last().cloned()
    else {
        panic!("release hands the place its map");
    };
    assert!(map.lookup(&stack_resource).is_none() && map.lookup(&nginx_resource).is_some());
    let (status, _) = act(&mut alice, &stack, json!({ "verb": "status" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a released adoption");

    // ── every act that reached the place is audited, never with what it answered ────────────
    let audited: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE workspace_id = $1 AND action = 'discovery.act'
            AND data->>'phase' = 'answered'
          ORDER BY at, id",
    )
    .bind(ws.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let outcomes: Vec<(&str, &str)> = audited
        .iter()
        .map(|d| (d["verb"].as_str().unwrap(), d["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ("restart", "ok"),
            ("stop", "ok"),
            ("status", "ok"),
            ("logs", "ok"),
            ("restart", "ok"),
            ("status", "ok"),
            ("restart", "source_offline"),
        ]
    );
    assert!(
        audited
            .iter()
            .all(|d| d.get("lines").is_none() && !d.to_string().contains("fixture log")),
        "a log's lines are not the audit's"
    );
    assert!(
        audited.iter().all(|d| d["surface"] == "console"),
        "the surface the person came through"
    );
    // Each answered act was asked first, in a row of its own.
    let asked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE workspace_id = $1 AND action = 'discovery.act'
            AND data->>'phase' = 'asked'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(asked, i64::try_from(audited.len()).unwrap());
    let acted: Vec<String> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, _)| t == "discovery.acted")
        .map(|(_, d)| d["verb"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        acted,
        vec!["restart", "stop", "restart", "restart"],
        "the verbs that change what runs"
    );
}

/// What a real scan of a Compose project reports, made by the build's own refiners (`stacks`,
/// `roles`, `databases`) from containers as the engine probe reports them; `up: false` is the
/// same host after `compose down` (no container left).
#[cfg(feature = "agent-discovery")]
fn real_scan(up: bool) -> Inventory {
    use ever_one_discovery_api::inventory::{ProbeReport, ProbeStatus};
    let container = |name: &str, image: &str, service: &str| {
        let mut item = Item::new("container", name, name)
            .in_state(ever_one_discovery_api::State::Running)
            .attr("image", image)
            .attr(
                "compose",
                json!({ "project": "shop", "service": service, "working_dir": "/srv/shop" }),
            );
        "engine".clone_into(&mut item.probe);
        item
    };
    let mut items = if up {
        vec![
            container("shop-app-1", "ghcr.io/example/shop:1", "app"),
            container("shop-db-1", "postgres:16", "db"),
        ]
    } else {
        Vec::new()
    };
    let mut unit = Item::new("unit", "nginx.service", "nginx");
    "units".clone_into(&mut unit.probe);
    items.push(unit);
    for refiner in ever_one_discovery_scan::standard().refiners() {
        refiner.refine(&mut items);
    }
    let report = |id: &str| ProbeReport {
        id: id.into(),
        version: 1,
        status: ProbeStatus::Ok,
        items: 1,
        took_ms: 1,
        note: None,
    };
    Inventory::assemble(1, 1, vec![report("engine"), report("units")], items)
}

#[cfg(feature = "agent-discovery")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stack_and_a_database_the_refiners_made_go_gone_after_compose_down() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "down").await;
    let box_ = place("down");
    let up = real_scan(true);
    let database = up
        .of_kind("database")
        .next()
        .expect("control: the refiners made a database item")
        .key
        .clone();
    assert!(up.item("stack:shop").is_some(), "control: and a stack");
    fake().script(
        ws,
        &box_,
        "Compose box",
        vec![
            Step::Inventory(Box::new(up)),
            Step::Inventory(Box::new(real_scan(false))),
        ],
    );
    scan_ok(&mut alice, &box_).await;
    scan_ok(&mut alice, &box_).await;
    let third = scan_ok(&mut alice, &box_).await;
    let events = events_of(&app, &third).await;
    for key in ["stack:shop", database.as_str(), "container:shop-app-1"] {
        assert!(
            has(&events, key, "gone"),
            "{key} went with compose down: {events:?}"
        );
    }
    let present = items(&mut alice, &box_, "").await;
    let keys: Vec<&str> = present.iter().map(|i| i["key"].as_str().unwrap()).collect();
    assert_eq!(
        keys,
        vec!["unit:nginx.service"],
        "control: the service stays"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_characters_never_stick_a_place_and_a_failed_scan_always_closes() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "nul").await;
    let box_ = place("nul");
    let with_nul = Inventory::assemble(
        1,
        1,
        Vec::new(),
        vec![
            Item::new("unit", "a.service", "a")
                .attr("exec", "/bin/a --name=x\u{0}y\u{1b}[2J")
                .attr(
                    "env",
                    json!([{ "name": "A", "secret": false, "x": "\u{0}" }]),
                ),
        ],
    );
    let mut nul_name =
        Inventory::assemble(1, 1, Vec::new(), vec![Item::new("unit", "b.service", "b")]);
    nul_name.items[0]
        .attrs
        .insert("ex\u{0}ec".into(), json!("/bin/b"));
    fake().script(
        ws,
        &box_,
        "Box",
        vec![
            Step::Inventory(Box::new(with_nul)),
            Step::Inventory(Box::new(nul_name)),
            Step::Fail(SourceError::Invalid(
                "the agent said \u{0}hunter2\u{0}".into(),
            )),
            Step::Fixture("small-server"),
        ],
    );
    // A NUL in a value is dropped: the scan stores (otherwise every scan of the place would fail in
    // the database).
    let first = scan_ok(&mut alice, &box_).await;
    assert_eq!(first["status"], "ok");
    let stored = items(&mut alice, &box_, "").await;
    assert_eq!(stored[0]["attrs"]["exec"], "/bin/a --name=xy[2J");
    assert_eq!(stored[0]["attrs"]["env"][0]["x"], "");
    // A NUL in a fact's name is refused, and the scan closes as failed.
    let (status, body) = scan(&mut alice, &box_).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "inventory_invalid");
    // A source's refusal quoting a NUL: 422, never a 500, and the scan closes as failed.
    let (status, body) = scan(&mut alice, &box_).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "source_invalid");
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_discovery.scans WHERE workspace_id = $1 AND status = 'running'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(running, 0, "no scan is left running");
    let errors: Vec<String> = sqlx::query_scalar(
        "SELECT error FROM p_discovery.scans WHERE workspace_id = $1 AND status = 'failed'",
    )
    .bind(ws.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(errors.len(), 2);
    assert!(errors.iter().all(|e| !e.contains('\u{0}')));
    // Control: the place is not stuck; a clean answer stores.
    scan_ok(&mut alice, &box_).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_goes_away_mid_scan_never_leaves_the_scan_running() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "drop").await;
    let box_ = place("drop");
    // The source answers only once the test opens the gate, so "still answering" below does not
    // depend on how fast the machine is.
    let gate = Gate::new();
    fake().script(
        ws,
        &box_,
        "Slow box",
        vec![
            Step::Held(gate.clone(), Box::new(Step::Fixture("small-server"))),
            Step::Fixture("small-server"),
        ],
    );
    // The client goes away while the source is still answering: the request is dropped once the
    // source reports it was asked (not after a fixed time, which a loaded machine can outrun), and
    // the source answers only when the gate opens.
    {
        let request = scan(&mut alice, &box_);
        tokio::pin!(request);
        let deadline = tokio::time::Instant::now() + super::GIVE_UP;
        loop {
            tokio::select! {
                // The request first: one that already answered is never taken for a drop.
                biased;
                answered = &mut request => {
                    panic!("the request answered before it was dropped: {answered:?}");
                }
                () = tokio::time::sleep(std::time::Duration::from_millis(2)) => {
                    if fake().calls(ws, &box_) > 0 {
                        break;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "the source was never asked"
                    );
                }
            }
        }
    }
    assert_eq!(fake().calls(ws, &box_), 1, "the source had been asked");
    // After the drop the source is still held: the scan runs.
    let status: String = sqlx::query_scalar(
        "SELECT status FROM p_discovery.scans WHERE workspace_id = $1 AND source_id = $2",
    )
    .bind(ws.to_string())
    .bind(&box_)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(status, "running", "dropped while the scan ran");
    // The source answers now; the scan finishes on its own and closes its row.
    gate.open();
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    loop {
        let status: String = sqlx::query_scalar(
            "SELECT status FROM p_discovery.scans WHERE workspace_id = $1 AND source_id = $2",
        )
        .bind(ws.to_string())
        .bind(&box_)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if status != "running" {
            assert_eq!(status, "ok");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the scan stayed running"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // And the next scan is accepted at once (no 409 for five minutes).
    scan_ok(&mut alice, &box_).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_of_an_adopted_stack_cannot_be_adopted_again_in_any_order() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "twice").await;
    let box_ = place("twice");
    fake().script(ws, &box_, "Box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let all = items(&mut alice, &box_, "").await;
    let id = |key: &str| {
        by_key(&all, key).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (stack, app_container, db) = (
        id("stack:shop"),
        id("container:shop-app-1"),
        id("container:shop-db-1"),
    );
    let adopt = |items: Vec<&String>| json!({ "items": items });
    let active = |app: &App| {
        let pool = app.inspect().clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM p_discovery.adoptions
                  WHERE workspace_id = $1 AND released_at IS NULL",
            )
            .bind(ws.to_string())
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    // Both in one request: the member comes with its stack, so it is refused by name.
    let (status, plan) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(adopt(vec![&stack, &app_container])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["refused"][0]["reason"], "comes_with");
    assert_eq!(plan["refused"][0]["with"], "stack:shop");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(adopt(vec![&stack, &app_container])),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(active(&app).await, 0);

    // A member first, then its stack: the stack no longer brings that member along.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(adopt(vec![&db])),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(adopt(vec![&stack])),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let includes = body["adoptions"][0]["includes"].clone();
    assert!(
        includes
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k == "container:shop-app-1"),
        "control: a member nobody adopted comes along: {includes}"
    );
    assert!(
        !includes
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k == "container:shop-db-1"),
        "an adopted member does not: {includes}"
    );

    // The stack first, then a member it brought: refused as already adopted.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(adopt(vec![&app_container])),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["detail"].as_str().unwrap().contains("already_adopted"),
        "{body}"
    );
    assert_eq!(active(&app).await, 2, "the db and the stack, once each");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_place_that_vanished_is_no_longer_scheduled_after_three_not_found_answers() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "vanish").await;
    let box_ = place("vanish");
    fake().script(ws, &box_, "Box", vec![Step::Fixture("empty")]);
    scan_ok(&mut alice, &box_).await;
    fake().forget(ws, &box_);
    let handler = app.jobs.handler("discovery.scan_due").unwrap();
    let rows = |app: &App| {
        let pool = app.inspect().clone();
        let box_ = box_.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT coalesce(error_reason, status) FROM p_discovery.scans
                  WHERE workspace_id = $1 AND source_id = $2 ORDER BY started_at DESC",
            )
            .bind(ws.to_string())
            .bind(&box_)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let age = |app: &App| {
        let pool = app.inspect().clone();
        async move {
            sqlx::query(
                "UPDATE p_discovery.scans SET started_at = started_at - interval '20 minutes'
                  WHERE workspace_id = $1",
            )
            .bind(ws.to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    for _ in 0..4 {
        age(&app).await;
        let outcome = handler.run(json!({ "workspace": ws.to_string() })).await;
        assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    }
    let seen = rows(&app).await;
    assert_eq!(
        seen,
        vec!["not_found", "not_found", "not_found", "ok"],
        "three scheduled scans record the vanished place, the fourth sweep leaves it alone"
    );
    // Listed again: scheduled again.
    fake().script(ws, &box_, "Box", vec![Step::Fixture("empty")]);
    age(&app).await;
    let outcome = handler.run(json!({ "workspace": ws.to_string() })).await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    assert_eq!(rows(&app).await[0], "ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_follows_when_the_row_its_cursor_came_from_was_removed() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "cursor").await;
    let box_ = place("cursor");
    fake().script(ws, &box_, "Box", vec![Step::Fixture("small-server")]);
    for _ in 0..4 {
        scan_ok(&mut alice, &box_).await;
    }
    let list = |cursor: &str| format!("/v1/discovery/scans?source=fixture:{box_}&limit=2{cursor}");
    let (_, first) = alice.call(Method::GET, &list(""), None).await;
    let next = first["next"].as_str().unwrap().to_owned();
    // Retention removes the row the cursor was taken from.
    sqlx::query("DELETE FROM p_discovery.scans WHERE id = $1")
        .bind(first["scans"][1]["id"].as_str().unwrap())
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, second) = alice
        .call(Method::GET, &list(&format!("&cursor={next}")), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["scans"].as_array().unwrap().len(), 2, "{second}");

    // Items the same way.
    let item_list =
        |cursor: &str| format!("/v1/discovery/items?source=fixture:{box_}&limit=3{cursor}");
    let (_, page) = alice.call(Method::GET, &item_list(""), None).await;
    let next = page["next"].as_str().unwrap().to_owned();
    sqlx::query("DELETE FROM p_discovery.items WHERE id = $1")
        .bind(page["items"][2]["id"].as_str().unwrap())
        .execute(app.inspect())
        .await
        .unwrap();
    let (_, rest) = alice
        .call(Method::GET, &item_list(&format!("&cursor={next}")), None)
        .await;
    assert_eq!(rest["items"].as_array().unwrap().len(), 3, "{rest}");
    assert!(rest["items"][0]["key"].as_str() > page["items"][2]["key"].as_str());
    // A cursor this list never gave is refused.
    let (status, _) = alice
        .call(Method::GET, &item_list("&cursor=zz"), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Adopts `items` (ids) and answers the adoption ids, in the order asked.
async fn adopt_all(client: &mut Client, items: &[String]) -> Vec<String> {
    adopt_each(client, items)
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// Adopts `items` (ids) and answers, in the order asked, each adoption's id and the name its place
/// knows it by: the id of the `adopted` resource it made.
async fn adopt_each(client: &mut Client, items: &[String]) -> Vec<(String, String)> {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": items })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["adoptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            let resource = a["resource"].as_str().unwrap();
            assert!(resource.starts_with("res_"), "{a}");
            (a["id"].as_str().unwrap().to_owned(), resource.to_owned())
        })
        .collect()
}

/// The id of the item `key` of `place`, present or gone.
async fn item_id(client: &mut Client, place: &str, key: &str) -> String {
    let all = [
        items(client, place, "").await,
        items(client, place, "&gone=true").await,
    ]
    .concat();
    by_key(&all, key).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// `POST …/actions` with `verb`, named `name` by the `Idempotency-Key` header.
async fn act_named(
    client: &mut Client,
    adoption: &str,
    verb: &str,
    name: &str,
) -> (StatusCode, Value) {
    client
        .call_with(
            Method::POST,
            &format!("/v1/discovery/adoptions/{adoption}/actions"),
            Some(json!({ "verb": verb })),
            &[("idempotency-key", name)],
        )
        .await
}

/// The phases (`asked`, `answered`) of the audit rows of acts on `adoption`, in order.
async fn phases(app: &App, adoption: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT data->>'phase' FROM one_audit WHERE action = 'discovery.act' AND target = $1
          ORDER BY at, id",
    )
    .bind(adoption)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The newest `answered` audit row of acts on `adoption`.
async fn answered(app: &App, adoption: &str) -> Option<Value> {
    sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE action = 'discovery.act' AND target = $1
            AND data->>'phase' = 'answered'
          ORDER BY at DESC LIMIT 1",
    )
    .bind(adoption)
    .fetch_optional(app.inspect())
    .await
    .unwrap()
}

/// A change sent and not confirmed is 504 `act_unconfirmed`, not "offline, try again"; a named act
/// (`Idempotency-Key`, `request`) is one act, which a retry re-attaches to instead of running it
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_not_confirmed_is_not_a_retry_and_a_named_act_runs_once() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "once").await;
    let box_ = place("once");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack_item = item_id(&mut alice, &box_, "stack:shop").await;
    let stack = adopt_all(&mut alice, &[stack_item]).await[0].clone();
    until_seen(ws, &box_, 1).await;
    let name = format!("stop-{}", ulid::Ulid::new());
    let (status, body) = act_named(&mut alice, &stack, "stop", &name).await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::OK, &json!("stopped"))
    );
    let (status, body) = act(&mut alice, &stack, json!({ "verb": "start" })).await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::OK, &json!("running"))
    );
    // The same named stop again: the place answers it from its record and does not stop.
    let (status, body) = act_named(&mut alice, &stack, "stop", &name).await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::OK, &json!("stopped"))
    );
    scan_ok(&mut alice, &box_).await;
    let now = items(&mut alice, &box_, "").await;
    assert_eq!(
        by_key(&now, "stack:shop").unwrap()["state"],
        "running",
        "the retry re-attached; the stop did not run twice"
    );
    // Control: an unnamed stop is a new act, and does stop.
    let (status, _) = act(&mut alice, &stack, json!({ "verb": "stop" })).await;
    assert_eq!(status, StatusCode::OK);
    scan_ok(&mut alice, &box_).await;
    let now = items(&mut alice, &box_, "").await;
    assert_eq!(by_key(&now, "stack:shop").unwrap()["state"], "stopped");

    // ── sent and not confirmed: 504, not retryable, recorded as such ────────────────────────
    fake().refuse_acts(
        ws,
        &box_,
        Some(SourceError::Unconfirmed(
            "no answer from node srv_1 in time".into(),
        )),
    );
    let (status, body) = act(&mut alice, &stack, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["reason"], "act_unconfirmed");
    assert_eq!(body["retryable"], false);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("check its status before trying again"),
        "{body}"
    );
    assert_eq!(
        answered(&app, &stack).await.unwrap()["outcome"],
        "act_unconfirmed"
    );
    // Control: a place that is offline (nothing was sent) is a retryable 503.
    fake().refuse_acts(
        ws,
        &box_,
        Some(SourceError::Offline("the agent is not connected".into())),
    );
    let (status, body) = act(&mut alice, &stack, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["retryable"], true);
    fake().refuse_acts(ws, &box_, None);
}

/// The act is audited before the place is asked, and a caller that goes away does not cut the verb
/// off between its two rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_act_whose_caller_went_away_is_carried_out_and_recorded() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "gone-caller").await;
    let box_ = place("gone-caller");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let nginx_item = item_id(&mut alice, &box_, "unit:nginx.service").await;
    let nginx = adopt_all(&mut alice, &[nginx_item]).await[0].clone();
    until_seen(ws, &box_, 1).await;
    // Control: an act whose caller waits has its `asked` and its `answered` row.
    let (status, _) = act(&mut alice, &nginx, json!({ "verb": "restart" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(phases(&app, &nginx).await, vec!["asked", "answered"]);

    // The caller goes away while the place holds the act at a gate: once the act's `asked` row is
    // written (the act reached the task that carries it out) and the act waits at the place. The
    // place answers only once the gate opens, after the caller went away, so neither a fixed cut (a
    // loaded machine reached the task 729 ms late) nor a test thread that stalls past the place's
    // answer decides the outcome.
    let gate = Gate::new();
    fake().hold_acts(ws, &box_, Some(gate.clone()));
    let asked = async {
        let deadline = tokio::time::Instant::now() + super::GIVE_UP;
        while phases(&app, &nginx).await.len() < 3 || !gate.waiting() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the act was never asked: {:?}",
                phases(&app, &nginx).await
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        () = asked => {}
        answer = act(&mut alice, &nginx, json!({ "verb": "stop" })) => {
            panic!("the caller was answered before it went away: {answer:?}")
        }
    }
    // The caller is gone; the place carries the act out now.
    gate.open();
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    while phases(&app, &nginx).await.len() < 4 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the act was cut off: {:?}",
            phases(&app, &nginx).await
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        phases(&app, &nginx).await,
        vec!["asked", "answered", "asked", "answered"]
    );
    assert_eq!(answered(&app, &nginx).await.unwrap()["outcome"], "ok");
    assert_eq!(
        acts(&fake().seen(ws, &box_)).last().unwrap().verb,
        ever_one_discovery_api::Verb::Stop,
        "the place carried it out"
    );
    fake().hold_acts(ws, &box_, None);
}

/// A map read before a release never lands after the release's map: an act and a hand-over at one
/// place take turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_during_an_act_leaves_the_place_with_the_newer_map() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "race").await;
    let box_ = place("race");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let ids = vec![
        item_id(&mut alice, &box_, "unit:nginx.service").await,
        item_id(&mut alice, &box_, "stack:shop").await,
    ];
    let adopted = adopt_each(&mut alice, &ids).await;
    let ((nginx, nginx_at), (stack, stack_at)) = (adopted[0].clone(), adopted[1].clone());
    let before = until_seen(ws, &box_, 1).await.len();

    // The act on the stack reads the map (with nginx); its hand-over is slow.
    fake().slow_next_sync(ws, &box_, std::time::Duration::from_millis(1_500));
    let mut other = twin(&alice);
    let acting = {
        let stack = stack.clone();
        tokio::spawn(async move { act(&mut other, &stack, json!({ "verb": "status" })).await })
    };
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    while fake().slow_sync_pending(ws, &box_) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the act never began"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Meanwhile nginx is released; its map (without nginx) is handed over in the background.
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{nginx}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = acting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    // Both maps landed (the act's, then the verb, then the release's), and the newer one last.
    until_seen(ws, &box_, before + 3).await;
    let last = fake().aliases(ws, &box_).unwrap();
    assert!(
        last.lookup(&nginx_at).is_none(),
        "the place still names the released adoption: {last:?}"
    );
    assert!(last.lookup(&stack_at).is_some(), "control: the stack stays");
}

/// An adoption whose item went is left out of its place's map, so one stale entry never blocks the
/// verbs on everything else there; acting on it says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_whose_item_went_does_not_block_the_others() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "went").await;
    let box_ = place("went");
    fake().script(
        ws,
        &box_,
        "Shop box",
        vec![
            Step::Fixture("small-server"),
            Step::Fixture("small-server-cache-gone"),
        ],
    );
    scan_ok(&mut alice, &box_).await;
    let ids = vec![
        item_id(&mut alice, &box_, "container:shop-cache-1").await,
        item_id(&mut alice, &box_, "unit:nginx.service").await,
    ];
    let adopted = adopt_each(&mut alice, &ids).await;
    let ((cache, cache_at), (nginx, nginx_at)) = (adopted[0].clone(), adopted[1].clone());
    until_seen(ws, &box_, 1).await;
    let (status, body) = act(&mut alice, &nginx, json!({ "verb": "status" })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "control, before the cache went: {body}"
    );
    // Two scans without the cache: it is gone (and the place no longer finds it).
    scan_ok(&mut alice, &box_).await;
    scan_ok(&mut alice, &box_).await;
    let gone = items(&mut alice, &box_, "&gone=true").await;
    assert!(by_key(&gone, "container:shop-cache-1").is_some());
    let (status, body) = act(&mut alice, &nginx, json!({ "verb": "status" })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the gone cache does not block nginx: {body}"
    );
    let map = fake().aliases(ws, &box_).unwrap();
    assert!(map.lookup(&cache_at).is_none() && map.lookup(&nginx_at).is_some());
    let (status, body) = act(&mut alice, &cache, json!({ "verb": "status" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["detail"].as_str().unwrap().contains("scan again"),
        "{body}"
    );
}

/// The adoption acted on is always in its place's map, even when the place has more adoptions than
/// a map carries (the oldest-first cap would leave it out).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adoption_acted_on_is_always_in_its_places_map() {
    use ever_one_discovery_api::adopt::MAX_ALIASES;
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "cap").await;
    let big = place("cap");
    let unit = |n: usize| Item::new("unit", &format!("u{n:05}.service"), format!("u{n}"));
    let many = Inventory::assemble(0, 0, Vec::new(), (0..=MAX_ALIASES).map(unit).collect());
    fake().script(ws, &big, "Big box", vec![Step::Inventory(Box::new(many))]);
    scan_ok(&mut alice, &big).await;
    let all: Vec<String> = items(&mut alice, &big, "")
        .await
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(all.len(), MAX_ALIASES + 1);
    let mut adopted = Vec::new();
    for chunk in all.chunks(200) {
        adopted.extend(adopt_each(&mut alice, chunk).await);
    }
    let (newest, newest_at) = adopted.last().unwrap().clone();
    let (status, body) = act(&mut alice, &newest, json!({ "verb": "status" })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the newest adoption is in the map: {body}"
    );
    let map = fake().aliases(ws, &big).unwrap();
    assert_eq!(map.len(), MAX_ALIASES, "the map's bound holds");
    assert!(map.lookup(&newest_at).is_some());
    assert!(
        map.lookup(&adopted[0].1).is_some(),
        "control: the oldest are kept after it"
    );
}

/// MCP counts only reads as read-only tools; a change is never behind a read permission, so a
/// member sees the read and not the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_counts_only_reads_among_the_discovery_tools_as_read_only() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, _) = owner(&app, "mcp").await;
    let mut mia = super::join(&app, &mut alice, &unique("mcp-member"), "member").await;
    let rpc = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let tools_of = async |client: &mut Client| -> Vec<Value> {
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
        let (status, _) = client
            .call(
                Method::POST,
                "/mcp",
                Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (_, tools) = client
            .call(Method::POST, "/mcp", Some(rpc(2, "tools/list", json!({}))))
            .await;
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["name"].as_str().unwrap().starts_with("discovery__"))
            .cloned()
            .collect()
    };
    let tools = tools_of(&mut alice).await;
    let tool = |name: &str| tools.iter().find(|t| t["name"] == name).cloned().unwrap();
    for t in &tools {
        let reads = t["annotations"]["readOnlyHint"] == true;
        let changes = t["inputSchema"]["properties"]["verb"]["enum"]
            .as_array()
            .is_some_and(|verbs| {
                verbs
                    .iter()
                    .any(|v| !matches!(v.as_str(), Some("status" | "logs")))
            });
        assert!(
            !(reads && (changes || t["annotations"]["destructiveHint"] == true)),
            "{} is advertised read-only and changes things",
            t["name"]
        );
    }
    let act = tool("discovery__act");
    assert_eq!(act["annotations"]["readOnlyHint"], false);
    assert_eq!(act["annotations"]["destructiveHint"], true);
    let inspect = tool("discovery__inspect");
    assert_eq!(
        inspect["annotations"]["readOnlyHint"], true,
        "control: the read is a read"
    );
    // A member may read adopted things and not change them.
    let theirs: Vec<String> = tools_of(&mut mia)
        .await
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        theirs.contains(&"discovery__inspect".to_owned()),
        "{theirs:?}"
    );
    assert!(!theirs.contains(&"discovery__act".to_owned()), "{theirs:?}");
}

/// The scan at first link finishes (and does not retry) for a place that is gone, retries one that
/// is listed offline, and scans a place at most once per ten minutes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scan_at_first_link_finishes_for_a_gone_place_and_is_rate_limited() {
    use ever_one_plugin_api::JobOutcome;
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "first-link").await;
    let job = app.jobs.handler("discovery.scan_connect").unwrap();
    let payload = |id: &str| json!({ "workspace": ws.to_string(), "source_kind": "fixture", "source_id": id });
    // A place its source no longer lists (a deleted server): done, nothing scanned.
    let gone = place("first-gone");
    assert!(matches!(job.run(payload(&gone)).await, JobOutcome::Done));
    assert_eq!(fake().calls(ws, &gone), 0);
    // Control: a place listed offline is tried again later.
    let away = place("first-away");
    fake().script(ws, &away, "Away", vec![Step::Fixture("small-server")]);
    fake().set_online(ws, &away, false);
    assert!(matches!(
        job.run(payload(&away)).await,
        JobOutcome::Retry(_)
    ));
    // A place with a scan at first link in the last ten minutes (it failed) is not scanned again.
    let flappy = place("first-flappy");
    fake().script(ws, &flappy, "Flappy", vec![Step::Fixture("small-server")]);
    sqlx::query(
        "INSERT INTO p_discovery.scans (id, workspace_id, source_kind, source_id, requested_by,
                                        status, finished_at)
         VALUES ($1, $2, 'fixture', $3, 'connect', 'failed', now())",
    )
    .bind(format!("scn_{}", ulid::Ulid::new()))
    .bind(ws.to_string())
    .bind(&flappy)
    .execute(app.inspect())
    .await
    .unwrap();
    assert!(matches!(job.run(payload(&flappy)).await, JobOutcome::Done));
    assert_eq!(fake().calls(ws, &flappy), 0, "rate-limited");
    // Control: a place never scanned is scanned, by `connect`.
    let fresh = place("first-fresh");
    fake().script(ws, &fresh, "Fresh", vec![Step::Fixture("small-server")]);
    assert!(matches!(job.run(payload(&fresh)).await, JobOutcome::Done));
    assert_eq!(fake().calls(ws, &fresh), 1);
    let (_, list) = alice
        .call(
            Method::GET,
            &format!("/v1/discovery/scans?source=fixture:{fresh}"),
            None,
        )
        .await;
    assert_eq!(list["scans"][0]["requested_by"], "connect");
}

/// `GET path` as `client`: the status and the answer.
async fn get(client: &mut Client, path: &str) -> (StatusCode, Value) {
    client.call(Method::GET, path, None).await
}

/// H59 (scenario 2): an adopted item becomes a resource of kind `adopted` (its spec the reference
/// to what was found, no placement, no release) in the project and environment the request names,
/// by default "Imported" (made once, when missing) and `production`; the adoption records it and
/// its place knows the item by its id. People cannot change, move or delete it from the resource
/// model: releasing the adoption removes it, and its history stays. Another workspace never sees
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adopted_item_is_a_resource_of_its_project_until_released() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "res").await;
    let (mut bob, _) = owner(&app, "res-other").await;
    let box_ = place("res");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack_item = item_id(&mut alice, &box_, "stack:shop").await;
    let nginx_item = item_id(&mut alice, &box_, "unit:nginx.service").await;
    let site_item = item_id(&mut alice, &box_, "site:nginx/shop.example.com/443").await;
    let backup_item = item_id(&mut alice, &box_, "unit:backup.service").await;
    let (status, _) = get(&mut alice, "/v1/projects/imported").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "control: no Imported project yet"
    );

    // ── the default: project "Imported" (made now) and environment `production` ─────────────
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack_item], "names": { stack_item.clone(): "Shop Stack!" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let adoption = body["adoptions"][0].clone();
    let (adoption_id, resource) = (
        adoption["id"].as_str().unwrap().to_owned(),
        adoption["resource"].as_str().unwrap().to_owned(),
    );
    assert_eq!(adoption["project"], "imported");
    assert_eq!(adoption["environment"], "production");
    let (status, project) = get(&mut alice, "/v1/projects/imported").await;
    assert_eq!(status, StatusCode::OK, "{project}");
    assert_eq!(project["kind"], "app", "no repository behind it");
    let (status, row) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["kind"], "adopted");
    assert_eq!(
        row["name"], "shop-stack",
        "a resource name made of the adoption's"
    );
    assert_eq!(row["environment"], "production");
    assert_eq!(row["project_id"], project["id"]);
    assert_eq!(
        row["spec"],
        json!({ "source_kind": "fixture", "source_id": box_, "item_key": "stack:shop" })
    );
    assert!(row["placement"].is_null(), "it runs where it is: {row}");
    assert_eq!(
        row["labels"]["ever.runs-on"], "Shop box",
        "where it runs, as its place is named"
    );
    let (_, listed) = get(
        &mut alice,
        "/v1/resources?project=imported&environment=production",
    )
    .await;
    let names = |list: &Value| -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&listed), vec!["shop-stack"]);
    // The adoption that made it, found by the resource (its page does this).
    let (status, by_resource) = get(
        &mut alice,
        &format!("/v1/discovery/adoptions?resource={resource}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_resource}");
    assert_eq!(by_resource["adoptions"].as_array().unwrap().len(), 1);
    assert_eq!(by_resource["adoptions"][0]["id"], adoption_id.as_str());

    // A second adoption with the defaults goes to the same project: never `imported-2`.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [nginx_item] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["adoptions"][0]["project"], "imported");
    let (_, listed) = get(&mut alice, "/v1/resources?project=imported").await;
    assert_eq!(names(&listed), vec!["nginx", "shop-stack"]);
    let (_, projects) = get(&mut alice, "/v1/projects").await;
    let imported = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["slug"].as_str().unwrap().starts_with("imported"))
        .count();
    assert_eq!(imported, 1, "{projects}");

    // ── the project and environment the person picks ────────────────────────────────────────
    let (status, ops) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": "ops", "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ops}");
    let ops = ops["slug"].as_str().unwrap().to_owned();
    let made = |list: &Value| list.as_array().map_or(0, Vec::len);
    let (_, before) = get(&mut alice, &format!("/v1/resources?project={ops}")).await;
    for (project, environment, status) in [
        ("nope-not-a-project", "production", StatusCode::NOT_FOUND),
        (ops.as_str(), "staging", StatusCode::NOT_FOUND),
    ] {
        let (got, body) = alice
            .call(
                Method::POST,
                "/v1/discovery/adoptions",
                Some(json!({ "items": [site_item], "project": project,
                             "environment": environment })),
            )
            .await;
        assert_eq!(got, status, "{project}/{environment}: {body}");
    }
    let (_, after) = get(&mut alice, &format!("/v1/resources?project={ops}")).await;
    assert_eq!(made(&after), made(&before), "a refusal leaves no resource");
    let (_, site) = get(&mut alice, &format!("/v1/discovery/items/{site_item}")).await;
    assert_eq!(site["adopted"], false, "nor an adoption");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [site_item, backup_item], "project": ops,
                         "environment": "development" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "control: {body}");
    assert!(
        body["adoptions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["project"] == ops.as_str() && a["environment"] == "development")
    );
    let (_, listed) = get(
        &mut alice,
        &format!("/v1/resources?project={ops}&environment=development"),
    )
    .await;
    assert_eq!(
        names(&listed),
        vec!["backup", "shop-example-com"],
        "{listed}"
    );

    // ── another workspace never sees it ─────────────────────────────────────────────────────
    let (status, _) = get(&mut bob, &format!("/v1/resources/{resource}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, theirs) = get(
        &mut bob,
        &format!("/v1/discovery/adoptions?resource={resource}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(theirs["adoptions"], json!([]));
    let (status, _) = get(&mut bob, "/v1/projects/imported").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "bob's team has none");

    // ── its owner keeps it: no change, move, clone, delete or release from the model ───────
    let refused = [
        (
            Method::PATCH,
            String::new(),
            json!({ "spec": { "source_kind": "fixture",
            "source_id": "elsewhere", "item_key": "stack:shop" } }),
        ),
        (Method::DELETE, String::new(), json!({})),
        (
            Method::POST,
            "/move".to_owned(),
            json!({ "placement": { "target": "t" } }),
        ),
        (Method::POST, "/clone".to_owned(), json!({ "name": "copy" })),
    ];
    for (method, tail, body) in refused {
        let (status, answer) = alice
            .call(
                method.clone(),
                &format!("/v1/resources/{resource}{tail}"),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {tail}: {answer}");
        assert!(answer.to_string().contains("managed-elsewhere"), "{answer}");
    }
    let (status, answer) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": "imported", "environment": "production",
                         "kind": "adopted", "name": "forged",
                         "spec": { "source_kind": "fixture", "source_id": box_,
                                   "item_key": "unit:backup.service" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "made by hand: {answer}");
    // Control: labels stay the person's.
    let (status, answer) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{resource}"),
            Some(json!({ "labels": { "team": "shop" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    // ── release: the resource goes, the history stays ──────────────────────────────────────
    let (status, released) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{adoption_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["resource"], resource.as_str());
    let (_, listed) = get(&mut alice, "/v1/resources?project=imported").await;
    assert_eq!(names(&listed), vec!["nginx"], "gone from its project");
    let (status, row) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(row["deleted_at"].is_string(), "a tombstone: {row}");
    let (status, answer) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{resource}/restore"),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "only an adoption brings it back: {answer}"
    );
    // Refused because it is managed elsewhere, not for another reason a restore can have.
    assert_eq!(answer["reason"], "managed_elsewhere", "{answer}");
    let (_, row) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert!(row["deleted_at"].is_string(), "still a tombstone: {row}");
    let detail = item(&mut alice, &stack_item).await;
    assert_eq!(detail["adopted"], false);
    assert_eq!(detail["adoptions"][0]["resource"], resource.as_str());
    assert!(detail["adoptions"][0]["released_at"].is_string());
    let audited: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, target FROM one_audit WHERE workspace_id = $1
            AND action IN ('resource.created', 'resource.deleted') AND target = $2 ORDER BY at",
    )
    .bind(ws.to_string())
    .bind(&resource)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        audited,
        vec![
            ("resource.created".to_owned(), resource.clone()),
            ("resource.deleted".to_owned(), resource.clone())
        ]
    );
    // Adopted again, it is a new resource (the tombstone keeps its name for a week).
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack_item] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    assert_ne!(again["adoptions"][0]["resource"], resource.as_str());
    // A release's place never changes: the source was only handed maps.
    assert!(
        acts(&fake().seen(ws, &box_)).is_empty(),
        "nothing was asked of the place but its alias maps"
    );
}

/// H59: what the resource model does with an `adopted` resource when the `discovery` plugin is off
/// (its kind is then registered by no plugin; a kind no plugin knows stands in for it here): the
/// row stays, listed and readable; nothing changes it (its kind is unknown), it gets no release; a
/// person can delete it to clean up, and its tombstone is purged like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adopted_resource_without_its_plugin_is_an_inert_row() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "off").await;
    let box_ = place("off");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let backup_item = item_id(&mut alice, &box_, "unit:backup.service").await;
    let adopted = adopt_each(&mut alice, &[backup_item]).await;
    let resource = adopted[0].1.clone();
    // The plugin goes: its kind is no longer registered. (A kind nobody registers stands in.)
    let orphan_kind = format!(
        "gone-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[16..]
    );
    sqlx::query("UPDATE p_resources.resources SET kind = $2 WHERE id = $1")
        .bind(&resource)
        .bind(&orphan_kind)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, row) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["kind"], orphan_kind.as_str());
    let (_, listed) = get(&mut alice, "/v1/resources?project=imported").await;
    assert_eq!(
        listed.as_array().unwrap().len(),
        1,
        "still listed: {listed}"
    );
    let (status, answer) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{resource}"),
            Some(json!({ "spec": { "source_kind": "x", "source_id": "y", "item_key": "z" } })),
        )
        .await;
    assert!(status.is_client_error(), "{status}: {answer}");
    assert!(answer.to_string().contains("unknown-kind"), "{answer}");
    let (status, answer) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{resource}/plan"),
            Some(json!({})),
        )
        .await;
    assert!(status.is_client_error(), "nothing to roll out: {answer}");
    // Cleaning up works like any resource. A kind no plugin knows may hold data, so an unexported
    // delete carries its name typed again (spec 022).
    let name = row["name"].as_str().unwrap().to_owned();
    let (status, answer) = alice
        .call(
            Method::DELETE,
            &format!("/v1/resources/{resource}?no_export=true&confirm={name}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (_, listed) = get(&mut alice, "/v1/resources?project=imported").await;
    assert_eq!(listed, json!([]));
}

// ── Adoptions: the resources they make, their locks and who may act ──────────────────────────

/// The signed-in person behind `client`, as the resource model sees them.
async fn principal_of(client: &mut Client) -> ever_one_core::Principal {
    let (status, me) = client.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    ever_one_core::Principal::Account {
        account: me["account"]["id"].as_str().unwrap().parse().unwrap(),
        session: ever_one_core::SessionId::new(),
    }
}

/// The resource model's `Resources` slot, as a plugin reaches it.
fn owned_slot(app: &App) -> ever_one_resources_api::Resources {
    slot_of(app, "discovery")
}

/// The copy of the resources slot the plugin `plugin` was given (bound to it).
fn slot_of(app: &App, plugin: &'static str) -> ever_one_resources_api::Resources {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new(plugin))
        .get::<ever_one_resources_api::Resources>()
        .unwrap()
}

/// The root's own copy of the resources slot, bound to no plugin: what it asks reaches the
/// resource model whatever plugin it names.
fn root_slot(app: &App) -> ever_one_resources_api::Resources {
    app.assembled
        .composition
        .host
        .resources()
        .get::<ever_one_resources_api::Resources>()
        .unwrap()
}

/// `plugin`'s request for an `adopted` resource of `item_key` at `place` in `project_id`'s
/// production, for `principal` in `ws` (what an adoption asks the resource model for).
fn adopted_request(
    plugin: &'static str,
    ws: WorkspaceId,
    principal: &ever_one_core::Principal,
    project_id: &str,
    place: &str,
    item_key: &str,
) -> ever_one_resources_api::slots::OwnedResource {
    ever_one_resources_api::slots::OwnedResource::new(
        ever_one_resources_api::slots::OwnedBy::new(plugin, ws, principal.clone()),
        project_id,
        "production",
        "adopted",
        item_key,
        json!({ "source_kind": "fixture", "source_id": place, "item_key": item_key }),
    )
}

/// Whether the resource `id` is a tombstone.
async fn tombstoned(app: &App, id: &str) -> bool {
    sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM p_resources.resources WHERE id = $1")
        .bind(id)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// Makes the resource `id` look two hours old.
async fn backdate(app: &App, id: &str) {
    sqlx::query(
        "UPDATE p_resources.resources SET created_at = now() - interval '2 hours' WHERE id = $1",
    )
    .bind(id)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// An app resource `name` in `project`'s `env` (an image by digest, so a release compiles).
async fn app_resource(client: &mut Client, project: &str, env: &str, name: &str) -> String {
    let digest = format!("sha256:{}", "a".repeat(64));
    let (status, r) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": project, "environment": env, "kind": "app", "name": name,
                         "spec": { "image": format!("ghcr.io/acme/{name}@{digest}"),
                                   "processes": [{ "name": "web",
                                                   "ports": [{ "name": "http", "port": 8080 }] }] } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    r["id"].as_str().unwrap().to_owned()
}

/// The `resource.deleted` audit rows of `id`: who removed it.
async fn removed_by(app: &App, ws: WorkspaceId, id: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT actor FROM one_audit WHERE workspace_id = $1 AND action = 'resource.deleted'
            AND target = $2 ORDER BY at",
    )
    .bind(ws.to_string())
    .bind(id)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The `adopted` resources of `ws`, oldest first: their ids and whether each is a tombstone.
async fn adopted_rows(app: &App, ws: WorkspaceId) -> Vec<(String, bool)> {
    sqlx::query_as(
        "SELECT id, deleted_at IS NOT NULL FROM p_resources.resources
          WHERE workspace_id = $1 AND kind = 'adopted' ORDER BY created_at, id",
    )
    .bind(ws.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// An adoption cut short between making its resource and recording itself (its process stopped)
/// leaves an `adopted` resource no adoption names; that state is made here the way the adoption
/// makes it, through the slot, with no adoption recorded. The hourly `discovery.orphans` sweep
/// removes it once it is old enough, through the resource model (a tombstone, with an audit row
/// naming the platform). It never touches a resource whose adoption is in force, one too young to
/// judge, a resource of another kind, or another workspace's when it sweeps one; a second run finds
/// nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_orphan_sweep_removes_adopted_resources_no_adoption_names() {
    use ever_one_plugin_api::JobOutcome;
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "orphans").await;
    let (mut bob, ws_bob) = owner(&app, "orphans-other").await;
    let (box_, bob_box) = (place("orphans"), place("orphans-other"));
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    fake().script(
        ws_bob,
        &bob_box,
        "Bob box",
        vec![Step::Fixture("small-server")],
    );
    scan_ok(&mut alice, &box_).await;
    scan_ok(&mut bob, &bob_box).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (adoption, live) = adopt_each(&mut alice, std::slice::from_ref(&stack))
        .await
        .remove(0);
    let bob_stack = item_id(&mut bob, &bob_box, "stack:shop").await;
    let (_, bob_live) = adopt_each(&mut bob, &[bob_stack]).await.remove(0);
    let (_, imported) = get(&mut alice, "/v1/projects/imported").await;
    let (_, bob_imported) = get(&mut bob, "/v1/projects/imported").await;
    let (project, bob_project) = (
        imported["id"].as_str().unwrap(),
        bob_imported["id"].as_str().unwrap(),
    );
    let slot = owned_slot(&app);
    let (alice_p, bob_p) = (principal_of(&mut alice).await, principal_of(&mut bob).await);
    // The cut-short adoptions: their resources made, their adoptions never recorded.
    let orphan = slot
        .create_owned(adopted_request(
            "discovery",
            ws,
            &alice_p,
            project,
            &box_,
            "unit:nginx.service",
        ))
        .await
        .unwrap()
        .id;
    let young = slot
        .create_owned(adopted_request(
            "discovery",
            ws,
            &alice_p,
            project,
            &box_,
            "unit:backup.service",
        ))
        .await
        .unwrap()
        .id;
    let bob_orphan = slot
        .create_owned(adopted_request(
            "discovery",
            ws_bob,
            &bob_p,
            bob_project,
            &bob_box,
            "unit:nginx.service",
        ))
        .await
        .unwrap()
        .id;
    let other_kind = app_resource(&mut alice, "imported", "production", "web").await;
    // Old enough to judge, all but `young` (the live adoption's too: its age is not why it stays).
    for id in [&orphan, &live, &other_kind, &bob_orphan, &bob_live] {
        backdate(&app, id).await;
    }

    let job = app.jobs.handler("discovery.orphans").unwrap();
    let alice_only = json!({ "workspace": ws.to_string() });
    assert!(matches!(
        job.run(alice_only.clone()).await,
        JobOutcome::Done
    ));
    assert!(tombstoned(&app, &orphan).await, "the orphan is removed");
    assert_eq!(
        removed_by(&app, ws, &orphan).await,
        vec![json!({ "kind": "system" })],
        "by the platform, through the resource model's audit"
    );
    for (id, why) in [
        (&live, "its adoption is in force"),
        (&young, "too young to judge"),
        (&other_kind, "not an adopted resource"),
        (&bob_orphan, "another workspace's, not swept with this one"),
        (&bob_live, "another workspace's adoption"),
    ] {
        assert!(!tombstoned(&app, id).await, "{why}");
    }
    let detail = item(&mut alice, &stack).await;
    assert_eq!(detail["adopted"], true, "the live adoption is untouched");
    assert_eq!(detail["adoptions"][0]["id"], adoption.as_str());

    // Again: nothing more is removed, and nothing is removed twice.
    assert!(matches!(job.run(alice_only).await, JobOutcome::Done));
    assert_eq!(removed_by(&app, ws, &orphan).await.len(), 1);
    assert!(!tombstoned(&app, &live).await && !tombstoned(&app, &young).await);

    // Control: bob's sweep takes bob's orphan, and only it.
    let bob_only = json!({ "workspace": ws_bob.to_string() });
    assert!(matches!(job.run(bob_only).await, JobOutcome::Done));
    assert!(tombstoned(&app, &bob_orphan).await);
    assert!(!tombstoned(&app, &bob_live).await);
}

/// An adoption runs in a task of its own, so a caller who goes away mid-request (a dropped
/// connection) does not cut it short: it is recorded, with its resource, all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_whose_caller_goes_away_is_recorded_all_the_same() {
    use std::time::Duration;
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "dropped").await;
    let box_ = place("dropped");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let nginx = item_id(&mut alice, &box_, "unit:nginx.service").await;
    // Naming the place (the resource's label) waits at a gate. The adoption names its places in its
    // own task, before it makes anything, so once the listing waits there the adoption has left its
    // caller behind, and the caller goes away then. A fixed 1.5 s cut could come before the request
    // reached that task on a loaded machine, and then nothing was adopted. The gate holds the
    // listing, not the adoption: the adoption stops waiting for names after 5 s
    // (`PLACE_NAMES_TIMEOUT`) and names the place by its id. So this test thread has those 5 s to
    // see the listing wait and open the gate. A thread stalled past them fails the test; another
    // listing of this workspace held first can fail it, when it cuts the caller before the request
    // reached the adoption's task. Neither can pass it with the adoption cut short.
    let gate = Gate::new();
    fake().hold_lists(ws, Some(gate.clone()));
    let named = async {
        let deadline = tokio::time::Instant::now() + super::GIVE_UP;
        while !gate.waiting() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the adoption never named its place"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        () = named => {}
        answer = alice.call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [nginx] })),
        ) => panic!("the caller was answered before it went away: {answer:?}"),
    }
    // The caller is gone; the place answers now.
    gate.open();
    fake().hold_lists(ws, None);
    let mut detail = Value::Null;
    for _ in 0..super::looks(100) {
        detail = item(&mut alice, &nginx).await;
        if detail["adopted"] == true {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(detail["adopted"], true, "recorded all the same: {detail}");
    let resource = detail["adoptions"][0]["resource"].as_str().unwrap();
    let (status, row) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert!(row["deleted_at"].is_null(), "with its resource: {row}");
    assert_eq!(row["labels"]["ever.runs-on"], "Shop box");
}

/// The default project is "Imported", and a request that names it (`Imported`, as the console shows
/// it, or `imported`, its slug, in any case) gets it, made when missing; any other project is
/// looked up by its slug, and one the workspace lacks is not found and nothing is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_project_is_named_in_any_case_and_any_other_must_exist() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "imported").await;
    let box_ = place("imported");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let nginx = item_id(&mut alice, &box_, "unit:nginx.service").await;
    let backup = item_id(&mut alice, &box_, "unit:backup.service").await;
    let site = item_id(&mut alice, &box_, "site:nginx/shop.example.com/443").await;
    let slugs = |projects: &Value| -> Vec<String> {
        projects["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["slug"].as_str().unwrap().to_owned())
            .collect()
    };
    let (_, before) = get(&mut alice, "/v1/projects").await;

    // A project the workspace lacks: not found, and nothing is made.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [site], "project": "no-such-project" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (_, after) = get(&mut alice, "/v1/projects").await;
    assert_eq!(slugs(&after), slugs(&before), "no project is made");
    assert_eq!(item(&mut alice, &site).await["adopted"], false);
    assert!(adopted_rows(&app, ws).await.is_empty(), "nor a resource");

    // "Imported", as the console and the CLI's help name it, or its slug, in any case: made once.
    for (chosen, project) in [
        (&stack, "Imported"),
        (&nginx, "imported"),
        (&backup, " IMPORTED "),
    ] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/discovery/adoptions",
                Some(json!({ "items": [chosen], "project": project })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}: {body}");
        assert_eq!(body["adoptions"][0]["project"], "imported", "{project}");
    }
    let (_, after) = get(&mut alice, "/v1/projects").await;
    let imported: Vec<String> = slugs(&after)
        .into_iter()
        .filter(|s| s.starts_with("imported"))
        .collect();
    assert_eq!(imported, vec!["imported"], "one project, never imported-2");
    let (_, listed) = get(&mut alice, "/v1/resources?project=imported").await;
    assert_eq!(listed.as_array().unwrap().len(), 3, "{listed}");
}

/// Everything that can refuse an adoption is checked before the default project is made, so an
/// environment the project lacks is not found and "Imported" does not exist afterwards. Controls:
/// the same request in a built-in environment makes it; once it exists, an environment it lacks is
/// still not found and one it has is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_refused_for_its_environment_leaves_no_project() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "staging").await;
    let box_ = place("staging");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let nginx = item_id(&mut alice, &box_, "unit:nginx.service").await;
    let (status, _) = get(&mut alice, "/v1/projects/imported").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "control: none yet");

    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack], "environment": "staging" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.to_string().contains("environment"), "{body}");
    let (status, project) = get(&mut alice, "/v1/projects/imported").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the refusal left no project: {project}"
    );
    assert_eq!(item(&mut alice, &stack).await["adopted"], false);
    assert!(adopted_rows(&app, ws).await.is_empty(), "nor a resource");

    // Control: a valid request makes it.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = get(&mut alice, "/v1/projects/imported").await;
    assert_eq!(status, StatusCode::OK);
    // With the project there: an environment it lacks is not found, one it has is used.
    let ask = json!({ "items": [nginx], "project": "imported", "environment": "staging" });
    let (status, body) = alice
        .call(Method::POST, "/v1/discovery/adoptions", Some(ask.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": "imported", "name": "staging" })),
        )
        .await;
    assert!(status.is_success(), "{body}");
    let (status, body) = alice
        .call(Method::POST, "/v1/discovery/adoptions", Some(ask))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["adoptions"][0]["environment"], "staging");
}

/// Only the plugin that registered a kind managed elsewhere acts on its resources, for a member of
/// the workspace, and a removal names the kind it expects. Each refusal leaves things as they were;
/// each control (the right caller) goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "each refusal next to the state it must leave alone"
)]
async fn only_the_kinds_owner_acts_on_its_resources_for_a_member() {
    use ever_one_core::{OneError, Principal};
    use ever_one_resources_api::slots::{OwnedBy, OwnedQuery};
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "owner").await;
    let (mut bob, _) = owner(&app, "owner-other").await;
    let box_ = place("owner");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (_, adopted) = adopt_each(&mut alice, &[stack]).await.remove(0);
    let (_, imported) = get(&mut alice, "/v1/projects/imported").await;
    let project = imported["id"].as_str().unwrap();
    let web = app_resource(&mut alice, "imported", "production", "web").await;
    let slot = owned_slot(&app);
    let (alice_p, bob_p) = (principal_of(&mut alice).await, principal_of(&mut bob).await);
    let key = "unit:nginx.service";
    let as_alice = |plugin| OwnedBy::new(plugin, ws, alice_p.clone());
    let resources_of_ws = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM p_resources.resources WHERE workspace_id = $1",
        )
        .bind(ws.to_string())
        .fetch_one(app.inspect())
        .await
        .unwrap()
    };
    let before = resources_of_ws().await;
    let refused_as = |got: &Result<(), OneError>, forbidden: bool, prefix: &str| match got {
        Err(OneError::Forbidden(why)) if forbidden => why.starts_with(prefix),
        Err(OneError::Invalid(why)) if !forbidden => why.starts_with(prefix),
        _ => false,
    };

    // Another plugin: refused by the resource model (asked through the root's copy of the slot,
    // bound to no plugin; a plugin's own copy refuses before, see
    // `a_plugins_resources_slot_speaks_only_for_that_plugin`).
    let root = root_slot(&app);
    let got = root
        .create_owned(adopted_request(
            "resources",
            ws,
            &alice_p,
            project,
            &box_,
            key,
        ))
        .await
        .map(|_| ());
    assert!(refused_as(&got, true, "not-the-owner"), "{got:?}");
    let got = root
        .remove_owned(&as_alice("resources"), "adopted", &adopted)
        .await;
    assert!(refused_as(&got, true, "not-the-owner"), "{got:?}");
    let got = root
        .list_owned(OwnedQuery::new(
            "resources",
            "adopted",
            std::time::Duration::ZERO,
        ))
        .await
        .map(|_| ());
    assert!(refused_as(&got, true, "not-the-owner"), "{got:?}");
    // A kind that is not managed elsewhere is nobody's to remove this way.
    let got = slot.remove_owned(&as_alice("discovery"), "app", &web).await;
    assert!(refused_as(&got, false, "not-managed-elsewhere"), "{got:?}");
    // A removal naming another kind than the resource's: refused.
    let got = slot
        .remove_owned(&as_alice("discovery"), "adopted", &web)
        .await;
    assert!(refused_as(&got, false, "kind-mismatch"), "{got:?}");
    // Someone who is not a member of the workspace (bob owns another team), in person or through
    // the assistant; and the platform, which only ever removes.
    let assistant = Principal::Assistant {
        on_behalf_of: bob_p.account().unwrap(),
        team_sso: false,
    };
    for outsider in [bob_p.clone(), assistant, Principal::System] {
        let got = slot
            .create_owned(adopted_request(
                "discovery",
                ws,
                &outsider,
                project,
                &box_,
                key,
            ))
            .await
            .map(|_| ());
        assert!(
            refused_as(&got, true, "not-a-member"),
            "{outsider:?}: {got:?}"
        );
    }
    let got = slot
        .remove_owned(
            &OwnedBy::new("discovery", ws, bob_p.clone()),
            "adopted",
            &adopted,
        )
        .await;
    assert!(refused_as(&got, true, "not-a-member"), "{got:?}");
    // The project registry makes a project only for a member.
    let directory = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("discovery"))
        .get::<ever_one_project_registry_api::ProjectDirectory>()
        .unwrap();
    let got = directory
        .ensure_app(ws, "Elsewhere", &bob_p)
        .await
        .map(|_| ());
    assert!(refused_as(&got, true, "not-a-member"), "{got:?}");
    let (status, _) = get(&mut alice, "/v1/projects/elsewhere").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no project was made");
    assert_eq!(
        resources_of_ws().await,
        before,
        "no refusal made a resource"
    );
    assert!(!tombstoned(&app, &adopted).await && !tombstoned(&app, &web).await);

    // Controls: the owner, for a member, makes, lists and removes; the registry makes a project.
    let made = slot
        .create_owned(adopted_request(
            "discovery",
            ws,
            &alice_p,
            project,
            &box_,
            key,
        ))
        .await
        .unwrap();
    let listed = slot
        .list_owned(
            OwnedQuery::new("discovery", "adopted", std::time::Duration::ZERO).in_workspace(ws),
        )
        .await
        .unwrap();
    let mut ids: Vec<&str> = listed.iter().map(|r| r.id.as_str()).collect();
    ids.sort_unstable();
    let mut want = vec![adopted.as_str(), made.id.as_str()];
    want.sort_unstable();
    assert_eq!(ids, want, "this workspace's live adopted resources only");
    slot.remove_owned(&as_alice("discovery"), "adopted", &made.id)
        .await
        .unwrap();
    assert!(tombstoned(&app, &made.id).await);
    // Removing it again is not an error.
    slot.remove_owned(&as_alice("discovery"), "adopted", &made.id)
        .await
        .unwrap();
    assert!(
        directory
            .ensure_app(ws, "Elsewhere", &alice_p)
            .await
            .is_ok()
    );
}

/// A resource's name has no fixed number of suffixes. With `web` and `web-2` … `web-50` taken in
/// the environment, an item adopted as `web` gets `web-51` (not refused with `name-taken` after 50
/// suffixes), and the other item of the request is adopted with it. What a request that fails after
/// making some resources leaves behind is covered by
/// `a_release_while_an_adoption_is_made_refuses_it_and_leaves_nothing_live` and
/// `an_adoption_past_its_deadline_records_nothing_and_removes_what_it_made`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adopted_name_takes_the_next_free_suffix_with_no_fixed_limit() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "half").await;
    let box_ = place("half");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let first = item_id(&mut alice, &box_, "unit:backup.service").await;
    let second = item_id(&mut alice, &box_, "unit:nginx.service").await;
    let (status, ops) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": "half", "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ops}");
    let ops = ops["slug"].as_str().unwrap().to_owned();
    // `web`, `web-2`, … `web-50` are taken.
    for n in 1..=50 {
        let name = if n == 1 {
            "web".to_owned()
        } else {
            format!("web-{n}")
        };
        app_resource(&mut alice, &ops, "production", &name).await;
    }

    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [first, second], "project": ops,
                         "names": { second.clone(): "web" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let adoptions = body["adoptions"].as_array().unwrap();
    assert_eq!(adoptions.len(), 2, "{body}");
    let name_of = |item: &str| {
        adoptions
            .iter()
            .find(|a| a["item"] == item)
            .and_then(|a| a["resource"].as_str())
            .unwrap()
            .to_owned()
    };
    let (first_resource, second_resource) = (name_of(&first), name_of(&second));
    let (status, row) = get(&mut alice, &format!("/v1/resources/{second_resource}")).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["name"], "web-51", "{row}");
    let (status, row) = get(&mut alice, &format!("/v1/resources/{first_resource}")).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert!(row["deleted_at"].is_null(), "{row}");
    let live: Vec<_> = adopted_rows(&app, ws)
        .await
        .into_iter()
        .filter(|(_, gone)| !gone)
        .collect();
    assert_eq!(live.len(), 2, "{live:?}");
}

/// Adopting needs `discovery:adopt`, not the right to make resources or projects. A role with only
/// `discovery:read` and `discovery:adopt` adopts, and "Imported" is made for it; making a resource
/// or a project by hand stays refused for that role.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_that_may_only_adopt_adopts_and_makes_nothing_by_hand() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "adopter").await;
    let box_ = place("adopter");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/roles/adopter"),
            Some(json!({ "label": "Adopter",
                         "permissions": ["discovery:read", "discovery:adopt"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // Accepting the invitation makes the team bob's current one (switching would need
    // `teams:read`, which this role lacks).
    let mut bob = super::join(&app, &mut alice, &unique("adopter-bob"), "adopter").await;
    let digest = format!("sha256:{}", "a".repeat(64));
    let by_hand = json!({ "project": "imported", "environment": "production", "kind": "app",
                          "name": "by-hand",
                          "spec": { "image": format!("ghcr.io/acme/by-hand@{digest}"),
                                    "processes": [{ "name": "web",
                                                    "ports": [{ "name": "http", "port": 8080 }] }] } });
    let new_project = json!({ "name": "by-hand", "kind": "app" });

    // By hand: refused. The resource model answers a role that grants none of its permissions
    // anywhere as it answers a non-member (404 `workspace`, before it looks for the project); the
    // projects plugin answers 403.
    let (status, body) = bob
        .call(Method::POST, "/v1/projects", Some(new_project.clone()))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = bob
        .call(Method::POST, "/v1/resources", Some(by_hand.clone()))
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (StatusCode::NOT_FOUND, Some("workspace")),
        "{body}"
    );
    let (status, _) = get(&mut alice, "/v1/projects/imported").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "control: no Imported yet");

    // Adopting: allowed, and "Imported" is made for it.
    let (status, plan) = bob
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack], "digest": plan["digest"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["adoptions"][0]["project"], "imported");
    let (status, project) = get(&mut alice, "/v1/projects/imported").await;
    assert_eq!(status, StatusCode::OK, "{project}");
    let resource = body["adoptions"][0]["resource"].as_str().unwrap();
    let (status, row) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["kind"], "adopted");
    // Still nothing by hand once the project exists.
    let (status, body) = bob
        .call(Method::POST, "/v1/resources", Some(by_hand.clone()))
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (StatusCode::NOT_FOUND, Some("workspace")),
        "{body}"
    );
    // Control: the very same requests are good ones; the team's owner makes both.
    let (status, body) = alice
        .call(Method::POST, "/v1/resources", Some(by_hand))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = alice
        .call(Method::POST, "/v1/projects", Some(new_project))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// A resource managed elsewhere cannot be protected from deletion (its owner removes it when the
/// adoption is released), gets no release from the releases slot (the guard itself answers, by its
/// reason), and its plan is refused for that reason, not for having no target. Controls: an app
/// resource is protected, cuts a release from its spec, and its plan is refused for having no
/// target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_managed_elsewhere_is_not_protected_released_or_planned() {
    use ever_one_core::OneError;
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "guards").await;
    let box_ = place("guards");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (_, adopted) = adopt_each(&mut alice, &[stack]).await.remove(0);
    let web = app_resource(&mut alice, "imported", "production", "web").await;

    // Finding 7: protection.
    let protect = json!({ "prevent_destroy": true });
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{adopted}"),
            Some(protect.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "managed_elsewhere", "{body}");
    let (_, row) = get(&mut alice, &format!("/v1/resources/{adopted}")).await;
    assert_eq!(row["prevent_destroy"], false);
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{adopted}"),
            Some(json!({ "prevent_destroy": false, "labels": { "team": "shop" } })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "leaving it off is no change: {body}"
    );
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{web}"),
            Some(protect),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "control: an app is protected: {body}"
    );
    assert_eq!(body["prevent_destroy"], true);

    // Finding 10: the releases slot's guard, reached on the adopted row itself.
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let from_spec = |id: &str| ever_one_resources_api::slots::SpecRelease {
        resource_id: id.to_owned(),
        reason: Some("deploy".into()),
        ..ever_one_resources_api::slots::SpecRelease::default()
    };
    let refused = releases.create_from_spec(from_spec(&adopted)).await;
    assert!(
        matches!(&refused, Err(OneError::Conflict(why)) if why.starts_with("managed-elsewhere")),
        "{refused:?}"
    );
    let cut: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.releases WHERE resource_id = $1")
            .bind(&adopted)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(cut, 0, "no release of it");
    let control = releases.create_from_spec(from_spec(&web)).await;
    assert!(control.is_ok(), "control: an app cuts one: {control:?}");

    // The plan: refused because it is managed elsewhere, not because it has no target.
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{adopted}/plan"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "managed_elsewhere", "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{web}/plan"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("not-placed"), "control: {body}");
}

/// The place's advisory lock as `pg_locks` shows it: `None` when nobody holds it, else the
/// transaction id of the session that holds it (`None` inside when its transaction has none).
async fn place_lock(app: &App, ws: WorkspaceId, place: &str) -> Option<Option<String>> {
    sqlx::query_scalar::<_, Option<String>>(
        "WITH k AS (SELECT hashtextextended($1, 0) AS k)
         SELECT a.backend_xid::text FROM pg_locks l
           JOIN pg_stat_activity a ON a.pid = l.pid
          CROSS JOIN k
          WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 1
            AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
            AND l.classid = ((k.k >> 32) & 4294967295)::oid
            AND l.objid = (k.k & 4294967295)::oid",
    )
    .bind(format!("discovery:{ws}:fixture:{place}"))
    .fetch_optional(app.inspect())
    .await
    .unwrap()
}

/// How many sessions wait for the place's advisory lock.
async fn place_lock_waiters(app: &App, ws: WorkspaceId, place: &str) -> i64 {
    sqlx::query_scalar(
        "WITH k AS (SELECT hashtextextended($1, 0) AS k)
         SELECT count(*) FROM pg_locks l CROSS JOIN k
          WHERE l.locktype = 'advisory' AND NOT l.granted AND l.objsubid = 1
            AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
            AND l.classid = ((k.k >> 32) & 4294967295)::oid
            AND l.objid = (k.k & 4294967295)::oid",
    )
    .bind(format!("discovery:{ws}:fixture:{place}"))
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// `ws`'s live `adopted` resources and its adoptions in force.
async fn progress(app: &App, ws: WorkspaceId) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM p_resources.resources
                  WHERE workspace_id = $1 AND kind = 'adopted' AND deleted_at IS NULL),
                (SELECT count(*) FROM p_discovery.adoptions
                  WHERE workspace_id = $1 AND released_at IS NULL)",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// The id of a transaction that has just committed.
async fn committed_xid(app: &App) -> String {
    let mut tx = app.inspect().begin().await.unwrap();
    let xid: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    xid
}

/// Whether durable consumers may read past `xid`: no transaction at or below it is still open.
async fn horizon_passed(app: &App, xid: &str) -> bool {
    sqlx::query_scalar("SELECT pg_snapshot_xmin(pg_current_snapshot()) > $1::xid8")
        .bind(xid)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// `n` units named `{tag}NNN`.
fn units(tag: &str, n: usize) -> Vec<Item> {
    (0..n)
        .map(|i| Item::new("unit", &format!("{tag}{i:03}.service"), format!("{tag}{i}")))
        .collect()
}

/// The ids of the items of `place` whose key starts with `prefix`.
async fn ids_of(client: &mut Client, place: &str, prefix: &str) -> Vec<String> {
    items(client, place, "")
        .await
        .iter()
        .filter(|i| i["key"].as_str().unwrap().starts_with(prefix))
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Starts adopting `items` through a second client of `client`'s session; the task answers.
fn adopt_later(client: &Client, body: Value) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let mut caller = twin(client);
    tokio::spawn(async move {
        caller
            .call(Method::POST, "/v1/discovery/adoptions", Some(body))
            .await
    })
}

/// An adoption makes its resources while it holds only its place's advisory lock, in a transaction
/// that has no transaction id, so the durable consumers of every workspace go on reading meanwhile;
/// it records all its adoptions at once in a short last step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_holds_no_transaction_id_while_it_makes_its_resources() {
    use std::time::Duration;
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "horizon").await;
    let big = place("horizon");
    let many = Inventory::assemble(0, 0, Vec::new(), units("u", 200));
    fake().script(ws, &big, "Big box", vec![Step::Inventory(Box::new(many))]);
    scan_ok(&mut alice, &big).await;
    let all = ids_of(&mut alice, &big, "unit:").await;
    assert_eq!(all.len(), 200);
    make_imported(&mut alice).await;
    let (held, adoption) = paused_while_making(&app, &alice, ws, json!({ "items": all })).await;
    let held = paused_one_later(&app, ws, held).await;
    assert_eq!(progress(&app, ws).await, (1, 0), "one made, none recorded");
    assert_eq!(
        place_lock(&app, ws, &big).await,
        Some(None),
        "the adoption holds its place, with no transaction id"
    );
    // The horizon passes a transaction that committed after the adoption began. The other tests'
    // transactions hold it back as well, so this waits for theirs to end.
    let marker = committed_xid(&app).await;
    let give_up = tokio::time::Instant::now() + Duration::from_mins(5);
    while !horizon_passed(&app, &marker).await {
        assert!(
            tokio::time::Instant::now() < give_up,
            "the horizon passed a transaction newer than the adoption while it ran. {}",
            super::horizon_holders(app.inspect()).await
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!adoption.is_finished(), "all this while it was being made");
    held.commit().await.unwrap();

    // It makes the others with no transaction id either.
    let mut seen = Vec::new();
    while !adoption.is_finished() {
        let holder = place_lock(&app, ws, &big).await;
        let (made_after, recorded) = progress(&app, ws).await;
        // Resources are made one after another and recorded only once all 200 are: before this
        // read it was still making them.
        if made_after < 200
            && recorded == 0
            && let Some(xid) = holder
        {
            seen.push(xid);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (status, body) = adoption.await.unwrap();
    assert!(
        seen.iter().all(Option::is_none),
        "no transaction id while it made them: {:?}",
        seen.iter().flatten().collect::<Vec<_>>()
    );
    // Control: the adoption itself is whole, all 200 recorded at once with their resources.
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let adoptions = body["adoptions"].as_array().unwrap();
    assert_eq!(adoptions.len(), 200);
    assert!(adoptions.iter().all(|a| a["resource"].as_str().is_some()));
    assert_eq!(progress(&app, ws).await, (200, 200));
    assert_eq!(
        place_lock(&app, ws, &big).await,
        None,
        "the lock went with it"
    );
}

/// The last step looks at the items again. A release while the resources are made changes what the
/// stack brings along (its container is no longer adopted), so the adoption is refused at the end:
/// nothing is recorded, and none of the resources it made stays live. Adopting again then plans
/// afresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_while_an_adoption_is_made_refuses_it_and_leaves_nothing_live() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "relook").await;
    let box_ = place("relook");
    let server = fixtures::named("small-server").unwrap();
    let mut everything = server.items.clone();
    everything.extend(units("x", 150));
    let inventory = Inventory::assemble(
        server.scanned_at_ms,
        server.took_ms,
        server.probes.clone(),
        everything,
    );
    fake().script(
        ws,
        &box_,
        "Shop box",
        vec![Step::Inventory(Box::new(inventory))],
    );
    scan_ok(&mut alice, &box_).await;
    let cache = item_id(&mut alice, &box_, "container:shop-cache-1").await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (first, _) = adopt_each(&mut alice, &[cache]).await.remove(0);
    let mut asked = vec![stack.clone()];
    asked.extend(ids_of(&mut alice, &box_, "unit:x").await);
    assert_eq!(asked.len(), 151);
    // While its resources are being made, the container's adoption is released.
    let (held, adoption) = paused_while_making(&app, &alice, ws, json!({ "items": asked })).await;
    let (status, released) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{first}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert!(!adoption.is_finished(), "released while it was being made");
    held.commit().await.unwrap();
    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "plan_changed", "{body}");
    assert_eq!(
        progress(&app, ws).await,
        (0, 0),
        "nothing recorded and nothing live"
    );
    let tombstones = adopted_rows(&app, ws)
        .await
        .into_iter()
        .filter(|(_, gone)| *gone)
        .count();
    assert!(tombstones >= 3, "what it made was removed: {tombstones}");
    // Control: asked again, the plan is made afresh (the stack now brings the container along).
    let adopted = adopt_each(&mut alice, &asked).await;
    assert_eq!(adopted.len(), 151);
    let detail = item(&mut alice, &stack).await;
    assert!(
        detail["adoptions"][0]["includes"]
            .as_array()
            .is_some_and(|i| i.iter().any(|k| k == "container:shop-cache-1")),
        "{detail}"
    );
}

/// A second adoption of a place while one is under way does not wait for the place (a waiting
/// request would hold a pooled connection for as long as the first takes): it answers 409
/// `adoption_under_way` at once, and nobody waits for the place's lock. Control: once the first is
/// done, the same request adopts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_adoption_of_a_busy_place_is_refused_at_once() {
    // Two adoptions at once, so the first one does not fill the server's limit: discovery keeps
    // them to a third of its pool (three connections each), so its pool needs six. Under
    // `ONE_DB_ROLES=isolated` the pool is exactly this one; under `off` it is the app's own pool,
    // and the pause below takes one more.
    let Some(app) = app_with_pool(URL, quick(), 8).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "busy").await;
    let box_ = place("busy");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let nginx = item_id(&mut alice, &box_, "unit:nginx.service").await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    // The first adoption is paused while it makes its resource, holding the place.
    make_imported(&mut alice).await;
    let (held, first) = paused_while_making(&app, &alice, ws, json!({ "items": [nginx] })).await;
    assert!(
        place_lock(&app, ws, &box_).await.is_some(),
        "the first adoption holds the place"
    );
    let (status, body) = adopt_at_once(&mut alice, &[&stack]).await;
    assert!(!first.is_finished(), "while the first was still under way");
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "adoption_under_way", "{body}");
    assert_eq!(body["retryable"], true, "{body}");
    assert_eq!(
        place_lock_waiters(&app, ws, &box_).await,
        0,
        "nobody waits for the place"
    );
    assert_eq!(item(&mut alice, &stack).await["adopted"], false);

    // Control: once the first is done, the same request adopts.
    held.commit().await.unwrap();
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [stack] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// An adoption that runs past its deadline (the setting `adopt_deadline_seconds`, 30 seconds here:
/// long enough for a busy machine to get to the making, which is then paused at the first of 200
/// resources until they are over) gives up at the next check: it answers 409, records nothing, and
/// removes again every resource it made, each with its tombstone and audit row. Control: an
/// adoption that fits in its deadline adopts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_past_its_deadline_records_nothing_and_removes_what_it_made() {
    const DEADLINE_SECONDS: u64 = 30;

    let settings = json!({
        "discovery-fake": { "enabled": true, "places": [] },
        "discovery": {
            "on_demand_interval_seconds": 0,
            "adopt_deadline_seconds": DEADLINE_SECONDS
        }
    });
    let Some(app) = app_with(URL, settings).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "deadline").await;
    let big = place("deadline");
    let many = Inventory::assemble(0, 0, Vec::new(), units("d", 200));
    fake().script(ws, &big, "Big box", vec![Step::Inventory(Box::new(many))]);
    scan_ok(&mut alice, &big).await;
    let all = ids_of(&mut alice, &big, "unit:").await;
    assert_eq!(all.len(), 200);
    make_imported(&mut alice).await;
    let (held, adoption) = paused_while_making(&app, &alice, ws, json!({ "items": all })).await;
    tokio::time::sleep(std::time::Duration::from_secs(DEADLINE_SECONDS + 1)).await;
    held.commit().await.unwrap();
    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("took too long"), "{body}");
    assert_eq!(
        progress(&app, ws).await,
        (0, 0),
        "nothing recorded and nothing live"
    );
    let made = adopted_rows(&app, ws).await;
    assert!(!made.is_empty(), "it made some before its deadline");
    assert!(
        made.iter().all(|(_, gone)| *gone),
        "and removed each again: {made:?}"
    );
    for (id, _) in &made {
        assert_eq!(removed_by(&app, ws, id).await.len(), 1, "{id}");
    }
    for id in &all {
        assert_eq!(item(&mut alice, id).await["adopted"], false);
    }

    // Control: one that fits in the deadline adopts.
    let adopted = adopt_each(&mut alice, &all[..2]).await;
    assert_eq!(adopted.len(), 2);
    assert_eq!(progress(&app, ws).await, (2, 2));
}

/// A manifest format for the test below only: `{"format": "e2e-raw", "manifest": <id>,
/// "resources": [{environment, kind, name, spec}]}` declares its resources as they are written,
/// whatever their kind (the installed format declares only kinds a manifest may hold).
struct RawManifest;

impl ever_one_resources_api::manifests::ManifestFormat for RawManifest {
    fn id(&self) -> &'static str {
        "e2e-raw"
    }

    fn accepts(&self, doc: &Value) -> bool {
        doc["format"] == "e2e-raw"
    }

    fn declare(
        &self,
        doc: &Value,
    ) -> Result<
        ever_one_resources_api::manifests::Declaration,
        Vec<ever_one_resources_api::schema::Problem>,
    > {
        use ever_one_resources_api::manifests::{DeclaredResource, MANIFEST_LABEL};
        let manifest = doc["manifest"].as_str().unwrap_or("raw").to_owned();
        let resources = doc["resources"].as_array().map_or_default(|all| {
            all.iter()
                .map(|r| DeclaredResource {
                    environment: r["environment"].as_str().unwrap_or_default().to_owned(),
                    kind: r["kind"].as_str().unwrap_or_default().to_owned(),
                    name: r["name"].as_str().unwrap_or_default().to_owned(),
                    spec: r["spec"].clone(),
                    labels: std::iter::once((MANIFEST_LABEL.to_owned(), manifest.clone()))
                        .collect(),
                })
                .collect()
        });
        Ok(ever_one_resources_api::manifests::Declaration {
            manifest,
            environments: vec!["production".to_owned()],
            resources,
            notes: Vec::new(),
        })
    }

    fn export(
        &self,
        _project: &str,
        _manifest: Option<&str>,
        _resources: &[ever_one_resources_api::manifests::ExistingResource],
    ) -> Result<Value, Vec<ever_one_resources_api::schema::Problem>> {
        Ok(Value::Null)
    }
}

/// A manifest cannot declare a resource of a kind managed elsewhere, even one that matches an
/// adopted resource exactly (its import would take the resource's `ever.runs-on` label and give it
/// the manifest's). The import is refused with 409 `managed_elsewhere`, in a plan too, and the
/// adopted resource keeps its labels. Control: the same manifest declaring an app imports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manifest_cannot_declare_an_adopted_resource() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    app.assembled
        .composition
        .host
        .resources()
        .get::<ever_one_resources_api::ManifestFormats>()
        .unwrap()
        .register(std::sync::Arc::new(RawManifest));
    let (mut alice, ws) = owner(&app, "declared").await;
    let box_ = place("declared");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (_, resource) = adopt_each(&mut alice, &[stack]).await.remove(0);
    let (status, before) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["labels"]["ever.runs-on"], "Shop box", "{before}");
    let declares = |kind: &str, name: &Value, spec: &Value, plan: bool| {
        json!({ "project": "imported", "plan": plan,
                "manifest": { "format": "e2e-raw", "manifest": "raw",
                              "resources": [{ "environment": "production", "kind": kind,
                                              "name": name, "spec": spec }] } })
    };

    for plan in [true, false] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/resources/import",
                Some(declares("adopted", &before["name"], &before["spec"], plan)),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "plan {plan}: {body}");
        assert_eq!(body["reason"], "managed_elsewhere", "plan {plan}: {body}");
    }
    let (_, after) = get(&mut alice, &format!("/v1/resources/{resource}")).await;
    assert_eq!(
        after["labels"], before["labels"],
        "its labels are untouched"
    );
    assert_eq!(after["spec"], before["spec"]);
    assert!(after["deleted_at"].is_null(), "{after}");
    let tagged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_resources.resources
          WHERE workspace_id = $1 AND labels ? 'ever.manifest'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(tagged, 0, "nothing was imported");

    // Control: the same manifest declaring an app imports it.
    let digest = format!("sha256:{}", "a".repeat(64));
    let spec = json!({ "image": format!("ghcr.io/acme/declared@{digest}"),
                       "processes": [{ "name": "web",
                                       "ports": [{ "name": "http", "port": 8080 }] }] });
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(declares("app", &json!("declared-web"), &spec, false)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["applied"], true, "{body}");
    assert_eq!(body["resources"][0]["action"], "create", "{body}");
}

/// One orphan sweep removes at most so many (the payload's `max_removals`, 2 here, lowers the caps
/// for one run), and the next run goes on with the rest. A payload whose `workspace` is not a
/// workspace id, or whose `max_removals` is not a positive integer, is parked and removes nothing
/// (rather than sweeping every workspace). Controls: the next run takes the third orphan, and the
/// adoption in force keeps its resource throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_orphan_sweep_removes_at_most_its_cap_and_refuses_a_bad_payload() {
    use ever_one_plugin_api::JobOutcome;
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "capped").await;
    let box_ = place("capped");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (_, live) = adopt_each(&mut alice, &[stack]).await.remove(0);
    let (_, imported) = get(&mut alice, "/v1/projects/imported").await;
    let project = imported["id"].as_str().unwrap();
    let slot = owned_slot(&app);
    let alice_p = principal_of(&mut alice).await;
    let mut orphans = Vec::new();
    for key in ["unit:a.service", "unit:b.service", "unit:c.service"] {
        let made = slot
            .create_owned(adopted_request(
                "discovery",
                ws,
                &alice_p,
                project,
                &box_,
                key,
            ))
            .await
            .unwrap();
        backdate(&app, &made.id).await;
        orphans.push(made.id);
    }
    backdate(&app, &live).await;
    let removed = || async {
        let mut n = 0;
        for id in &orphans {
            n += usize::from(tombstoned(&app, id).await);
        }
        n
    };
    let job = app.jobs.handler("discovery.orphans").unwrap();

    for bad in [
        json!({ "workspace": "not-a-workspace" }),
        json!({ "workspace": 7 }),
        json!({ "workspace": ws.to_string(), "max_removals": 0 }),
        json!({ "workspace": ws.to_string(), "max_removals": "2" }),
    ] {
        let outcome = job.run(bad.clone()).await;
        assert!(matches!(outcome, JobOutcome::Park(_)), "{bad}: {outcome:?}");
        assert_eq!(removed().await, 0, "{bad}: nothing removed");
    }

    let outcome = job
        .run(json!({ "workspace": ws.to_string(), "max_removals": 2 }))
        .await;
    assert!(matches!(outcome, JobOutcome::Done), "{outcome:?}");
    assert_eq!(removed().await, 2, "at most its cap");
    assert!(!tombstoned(&app, &live).await);

    // Control: the next run goes on with the rest.
    let outcome = job.run(json!({ "workspace": ws.to_string() })).await;
    assert!(matches!(outcome, JobOutcome::Done), "{outcome:?}");
    assert_eq!(removed().await, 3);
    assert!(
        !tombstoned(&app, &live).await,
        "the adoption in force keeps its resource"
    );
}

/// A resource model that makes nothing: what a plugin would try to install in place of the real
/// one.
struct Nothing;

#[async_trait::async_trait]
impl ever_one_resources_api::slots::ResourceInstances for Nothing {
    async fn create_instance(
        &self,
        _: ever_one_resources_api::slots::InstanceRequest,
    ) -> Result<String, ever_one_core::OneError> {
        Err(ever_one_core::OneError::invalid("nothing"))
    }

    async fn remove_instance(&self, _: &str) -> Result<(), ever_one_core::OneError> {
        Ok(())
    }
}

/// Every other shared slot's provider, knowing nothing: what a plugin would try to install in place
/// of the real ones.
struct Nobody;

mod nobody {
    use ever_one_core::{AccountId, OneError, WorkspaceId};
    use ever_one_project_registry_api::{ConfigFile, ConfigWrite, ProjectRef, Projects};
    use ever_one_resources_api::schema::Problem;
    use ever_one_resources_api::slots::{
        CatalogReader, CatalogScope, CreatedRelease, EnvironmentInfo, KeepScope, NewRelease,
        PlacementRequest, PlacementValidator, ReleaseInfo, ReleaseStore, ResourceInfo,
        ResourceReader, ResourceSnapshot,
    };
    use serde_json::Value;

    use super::Nobody;

    fn none<T>() -> Result<T, OneError> {
        Err(OneError::NotConfigured("nobody".into()))
    }

    #[async_trait::async_trait]
    impl ReleaseStore for Nobody {
        async fn create(&self, _: NewRelease) -> Result<CreatedRelease, OneError> {
            none()
        }

        async fn keep_set(&self, _: KeepScope) -> Result<Vec<String>, OneError> {
            none()
        }

        async fn set_current(&self, _: &str) -> Result<(), OneError> {
            none()
        }
    }

    #[async_trait::async_trait]
    impl CatalogReader for Nobody {
        async fn resource(
            &self,
            _: WorkspaceId,
            _: &str,
        ) -> Result<Option<ResourceInfo>, OneError> {
            none()
        }

        async fn resource_named(
            &self,
            _: WorkspaceId,
            _: &str,
            _: &str,
        ) -> Result<Option<ResourceInfo>, OneError> {
            none()
        }

        async fn resources(
            &self,
            _: WorkspaceId,
            _: CatalogScope,
        ) -> Result<Vec<ResourceInfo>, OneError> {
            none()
        }

        async fn environment(
            &self,
            _: WorkspaceId,
            _: &str,
        ) -> Result<Option<EnvironmentInfo>, OneError> {
            none()
        }

        async fn environment_named(
            &self,
            _: WorkspaceId,
            _: &str,
            _: &str,
        ) -> Result<Option<EnvironmentInfo>, OneError> {
            none()
        }

        async fn release(&self, _: WorkspaceId, _: &str) -> Result<Option<ReleaseInfo>, OneError> {
            none()
        }
    }

    #[async_trait::async_trait]
    impl ResourceReader for Nobody {
        async fn get(&self, _: &str) -> Result<Option<ResourceSnapshot>, OneError> {
            none()
        }
    }

    #[async_trait::async_trait]
    impl PlacementValidator for Nobody {
        async fn validate(&self, _: PlacementRequest<'_>) -> Result<Vec<Problem>, OneError> {
            none()
        }
    }

    #[async_trait::async_trait]
    impl Projects for Nobody {
        async fn resolve(&self, _: WorkspaceId, _: &str) -> Result<Option<ProjectRef>, OneError> {
            none()
        }

        async fn by_id(&self, _: &str) -> Result<Option<ProjectRef>, OneError> {
            none()
        }

        async fn list(&self, _: WorkspaceId) -> Result<Vec<ProjectRef>, OneError> {
            none()
        }

        async fn read_config(
            &self,
            _: WorkspaceId,
            _: Option<&ProjectRef>,
            _: ConfigFile,
            _: AccountId,
        ) -> Result<Option<Value>, OneError> {
            none()
        }

        async fn patch_config(
            &self,
            _: WorkspaceId,
            _: Option<&ProjectRef>,
            _: ConfigFile,
            _: AccountId,
            _: &Value,
        ) -> Result<ConfigWrite, OneError> {
            none()
        }
    }
}

/// The copy of the shared slot `T` the plugin `plugin` was given.
fn copy_of<T: Clone + Send + Sync + 'static>(app: &App, plugin: &'static str) -> T {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new(plugin))
        .get::<T>()
        .unwrap()
}

/// Each plugin's copy of the resources slot speaks for that plugin only. Through the `projects`
/// plugin's copy, nothing is made, listed or removed in discovery's name (`not-the-caller`, before
/// the resource model is asked). No plugin's copy but the resource model's own installs the
/// provider every copy shares (`not-the-provider`). A plugin's copy is bound once, so it can
/// neither be rebound as the provider to install nor rebound to discovery to remove in its name
/// (`not-the-root`); the same holds for every other shared slot with an `install` (releases, the
/// resource catalog and reader, placement, the project directory), each installed at start by its
/// provider's own copy. Control: discovery's own copy makes and removes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_resources_slot_speaks_only_for_that_plugin() {
    use ever_one_core::OneError;
    use ever_one_resources_api::slots::{OwnedBy, OwnedQuery};
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "caller").await;
    let box_ = place("caller");
    fake().script(ws, &box_, "Shop box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &box_).await;
    let stack = item_id(&mut alice, &box_, "stack:shop").await;
    let (_, adopted) = adopt_each(&mut alice, &[stack]).await.remove(0);
    let (_, imported) = get(&mut alice, "/v1/projects/imported").await;
    let project = imported["id"].as_str().unwrap();
    let alice_p = principal_of(&mut alice).await;
    let as_discovery = OwnedBy::new("discovery", ws, alice_p.clone());
    let before = adopted_rows(&app, ws).await;
    let refused = |got: &Result<(), OneError>| match got {
        Err(OneError::Forbidden(why)) => why.starts_with("not-the-caller"),
        _ => false,
    };

    let other = slot_of(&app, "projects");
    let got = other
        .create_owned(adopted_request(
            "discovery",
            ws,
            &alice_p,
            project,
            &box_,
            "unit:nginx.service",
        ))
        .await
        .map(|_| ());
    assert!(refused(&got), "{got:?}");
    let got = other
        .owned_maker(as_discovery.clone(), "adopted")
        .await
        .map(|_| ());
    assert!(refused(&got), "{got:?}");
    let got = other.remove_owned(&as_discovery, "adopted", &adopted).await;
    assert!(refused(&got), "{got:?}");
    let got = other
        .list_owned(OwnedQuery::new(
            "discovery",
            "adopted",
            std::time::Duration::ZERO,
        ))
        .await
        .map(|_| ());
    assert!(refused(&got), "{got:?}");
    assert_eq!(
        adopted_rows(&app, ws).await,
        before,
        "nothing made or removed"
    );
    // No plugin's copy installs another resource model for every plugin.
    for plugin in ["discovery", "projects"] {
        let got = slot_of(&app, plugin).install(std::sync::Arc::new(Nothing));
        assert!(
            matches!(&got, Err(OneError::Forbidden(why)) if why.starts_with("not-the-provider")),
            "{plugin}: {got:?}"
        );
    }

    // A copy is bound once. Rebound as the provider, to install, or to discovery, to remove in its
    // name: refused, and nothing is made, removed or replaced.
    let not = |got: Result<(), OneError>, code: &str| {
        assert!(
            matches!(&got, Err(OneError::Forbidden(why)) if why.starts_with(code)),
            "{code}: {got:?}"
        );
    };
    let projects_copy = slot_of(&app, "projects");
    not(
        projects_copy.bound_as_provider("projects").map(|_| ()),
        "not-the-root",
    );
    not(
        projects_copy.bound_to("discovery").map(|_| ()),
        "not-the-root",
    );
    not(
        slot_of(&app, "discovery")
            .bound_as_provider("resources")
            .map(|_| ()),
        "not-the-root",
    );
    // Every other shared slot with an `install`: another plugin's copy neither installs nor is
    // rebound (not even as the plugin that provides it).
    {
        use ever_one_project_registry_api::ProjectDirectory;
        use ever_one_resources_api::slots::{Placement, Releases, ResourceCatalog, ResourceSpecs};
        use std::sync::Arc;
        for plugin in ["discovery", "teams"] {
            let releases = copy_of::<Releases>(&app, plugin);
            not(releases.install(Arc::new(Nobody)), "not-the-provider");
            not(
                releases.bound_as_provider("resources").map(|_| ()),
                "not-the-root",
            );
            let catalog = copy_of::<ResourceCatalog>(&app, plugin);
            not(catalog.install(Arc::new(Nobody)), "not-the-provider");
            not(
                catalog.bound_as_provider("resources").map(|_| ()),
                "not-the-root",
            );
            let specs = copy_of::<ResourceSpecs>(&app, plugin);
            not(specs.install(Arc::new(Nobody)), "not-the-provider");
            not(
                specs.bound_as_provider("resources").map(|_| ()),
                "not-the-root",
            );
            let placement = copy_of::<Placement>(&app, plugin);
            not(placement.install(Arc::new(Nobody)), "not-the-provider");
            not(
                placement.bound_as_provider("compute").map(|_| ()),
                "not-the-root",
            );
            let directory = copy_of::<ProjectDirectory>(&app, plugin);
            not(directory.install(Arc::new(Nobody)), "not-the-provider");
            not(
                directory.bound_as_provider("projects").map(|_| ()),
                "not-the-root",
            );
        }
        // Each provider still installs: every slot was filled at start through its provider's
        // own bound copy (a refused install there would have stopped the server), and the
        // providers' copies are bound as well.
        assert!(copy_of::<Releases>(&app, "discovery").is_installed());
        assert!(copy_of::<ResourceCatalog>(&app, "discovery").is_installed());
        assert!(copy_of::<ResourceSpecs>(&app, "discovery").is_installed());
        assert!(copy_of::<Placement>(&app, "discovery").is_installed());
        assert!(copy_of::<ProjectDirectory>(&app, "discovery").is_installed());
        assert!(
            copy_of::<Releases>(&app, "resources")
                .bound_to("x")
                .is_err()
        );
        assert!(copy_of::<Placement>(&app, "compute").bound_to("x").is_err());
        assert!(
            copy_of::<ProjectDirectory>(&app, "projects")
                .bound_to("x")
                .is_err()
        );
        // Still the real ones: the directory finds the project the adoption made.
        let found = copy_of::<ProjectDirectory>(&app, "discovery")
            .resolve(ws, "imported")
            .await
            .unwrap();
        assert_eq!(found.id, project);
    }

    // Control: discovery's own copy makes and removes (through the resource model, still the
    // one installed).
    let own = owned_slot(&app);
    let made = own
        .create_owned(adopted_request(
            "discovery",
            ws,
            &alice_p,
            project,
            &box_,
            "unit:nginx.service",
        ))
        .await
        .unwrap();
    own.remove_owned(&as_discovery, "adopted", &made.id)
        .await
        .unwrap();
    assert!(tombstoned(&app, &made.id).await);
    assert!(!tombstoned(&app, &adopted).await);
}

/// An adoption asks once whether its person may make its resources, not once per item, and once
/// more in its last step. Bob (a member who may adopt) adopts 200 items; while their resources are
/// being made, he is removed from the team. The making goes on to all 200 (no item asks
/// again), then the last step refuses with 403 `not-a-member`: nothing is recorded, and every
/// resource made is removed again by the platform (the resource model refuses a removal by someone
/// who is no longer a member). A new adoption of his is refused; control: Alice adopts the same
/// items.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_asks_once_whether_its_person_may_make_its_resources() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "asked-once").await;
    let big = place("asked-once");
    let mut many = units("m", 200);
    let spare = Item::new("unit", "spare.service", "spare".to_owned());
    many.push(spare);
    let inventory = Inventory::assemble(0, 0, Vec::new(), many);
    fake().script(
        ws,
        &big,
        "Big box",
        vec![Step::Inventory(Box::new(inventory))],
    );
    scan_ok(&mut alice, &big).await;
    let all = ids_of(&mut alice, &big, "unit:m").await;
    assert_eq!(all.len(), 200);
    let spare = item_id(&mut alice, &big, "unit:spare.service").await;
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/roles/adopter"),
            Some(json!({ "label": "Adopter",
                         "permissions": ["discovery:read", "discovery:adopt"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut bob = super::join(&app, &mut alice, &unique("asked-once-bob"), "adopter").await;
    let bob_account = principal_of(&mut bob).await.account().unwrap();

    make_imported(&mut alice).await;
    let (held, adoption) = paused_while_making(&app, &bob, ws, json!({ "items": all })).await;
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/teams/{ws}/members/{bob_account}"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    assert!(
        !adoption.is_finished(),
        "removed while the resources were being made"
    );
    held.commit().await.unwrap();
    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("not-a-member"), "{body}");
    assert_eq!(
        progress(&app, ws).await,
        (0, 0),
        "nothing recorded, and nothing it made live"
    );
    // All 200 were made (no item asked again), and each was removed by the platform: the
    // resource model would refuse Bob now.
    let made = adopted_rows(&app, ws).await;
    assert_eq!(made.len(), 200, "the making asked once, not per item");
    for (id, gone) in &made {
        assert!(*gone, "{id}");
        assert_eq!(
            removed_by(&app, ws, id).await,
            vec![json!({ "kind": "system" })],
            "{id}"
        );
    }

    // A new adoption of his is refused.
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [spare] })),
        )
        .await;
    assert!(status.is_client_error(), "{status} {body}");
    assert_eq!(item(&mut alice, &spare).await["adopted"], false);
    // Control: Alice, still a member, adopts the same items.
    assert_eq!(adopt_all(&mut alice, &all).await.len(), 200);
    assert_eq!(progress(&app, ws).await, (200, 200));
}

/// Bob's role loses `discovery:adopt` while the 200 resources of his adoption are made. The making
/// asked once (he is still a member, so all 200 are made), and the last step asks again: 403, his
/// role no longer includes the permission; nothing is recorded, and every resource made is removed
/// again by the platform. Control: with the permission given back, he adopts the same items.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_whose_person_lost_the_permission_meanwhile_records_nothing() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "lost-role").await;
    let big = place("lost-role");
    let inventory = Inventory::assemble(0, 0, Vec::new(), units("r", 200));
    fake().script(
        ws,
        &big,
        "Big box",
        vec![Step::Inventory(Box::new(inventory))],
    );
    scan_ok(&mut alice, &big).await;
    let all = ids_of(&mut alice, &big, "unit:r").await;
    assert_eq!(all.len(), 200);
    let role = |permissions: Value| json!({ "label": "Adopter", "permissions": permissions });
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/roles/adopter"),
            Some(role(json!(["discovery:read", "discovery:adopt"]))),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut bob = super::join(&app, &mut alice, &unique("lost-role-bob"), "adopter").await;

    make_imported(&mut alice).await;
    let (held, adoption) = paused_while_making(&app, &bob, ws, json!({ "items": all })).await;
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/roles/adopter"),
            Some(role(json!(["discovery:read"]))),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(
        !adoption.is_finished(),
        "the role changed while the resources were being made"
    );
    held.commit().await.unwrap();
    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.to_string()
            .contains("your role no longer includes `discovery:adopt`"),
        "{body}"
    );
    assert_eq!(
        progress(&app, ws).await,
        (0, 0),
        "nothing recorded, and nothing it made live"
    );
    let made = adopted_rows(&app, ws).await;
    assert_eq!(made.len(), 200, "the making asked once, not per item");
    for (id, gone) in &made {
        assert!(*gone, "{id}");
        assert_eq!(
            removed_by(&app, ws, id).await,
            vec![json!({ "kind": "system" })],
            "{id}"
        );
    }

    // Control: the permission given back, he adopts the same items.
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/roles/adopter"),
            Some(role(json!(["discovery:read", "discovery:adopt"]))),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(adopt_all(&mut bob, &all).await.len(), 200);
    assert_eq!(progress(&app, ws).await, (200, 200));
}

/// The scans of `place`, newest first: each one's error reason, or its status.
async fn scan_rows(app: &App, ws: WorkspaceId, place: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT coalesce(error_reason, status) FROM p_discovery.scans
          WHERE workspace_id = $1 AND source_id = $2 ORDER BY started_at DESC, id DESC",
    )
    .bind(ws.to_string())
    .bind(place)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// Moves the scans of `place` `minutes` into the past (its last scan is then that old).
async fn age_scans(app: &App, ws: WorkspaceId, place: &str, minutes: i32) {
    sqlx::query(
        "UPDATE p_discovery.scans
            SET started_at = started_at - make_interval(mins => $3),
                finished_at = finished_at - make_interval(mins => $3)
          WHERE workspace_id = $1 AND source_id = $2",
    )
    .bind(ws.to_string())
    .bind(place)
    .bind(minutes)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// The app project "Imported" of `client`'s team, where adopted resources go, made beforehand.
async fn make_imported(client: &mut Client) {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": "Imported", "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["slug"], "imported", "{body}");
}

/// The lock of `ws`'s project "Imported" (which must exist), held as the project's deletion would
/// hold it: every new resource takes it shared and waits. Returns the transaction that holds it and
/// its session.
async fn imported_held(
    pool: sqlx::PgPool,
    ws: WorkspaceId,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let project: String = sqlx::query_scalar(
        "SELECT id FROM p_projects.projects WHERE workspace_id = $1 AND slug = 'imported'",
    )
    .bind(ws.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut held = pool.begin().await.unwrap();
    let pid = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM pg_advisory_xact_lock(hashtextextended($1, 0))",
    )
    .bind(format!("resources.project:{project}"))
    .fetch_one(&mut *held)
    .await
    .unwrap();
    (held, pid)
}

/// Waits until `n` sessions wait for the session `pid`.
async fn until_waiting(app: &App, pid: i32, n: i64) {
    use std::time::Duration;
    let give_up = tokio::time::Instant::now() + Duration::from_mins(10);
    while waiting_on(app, pid).await < n {
        assert!(
            tokio::time::Instant::now() < give_up,
            "{n} sessions wait for {pid}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// An adoption of `adopter` paused while it makes its resources. The making has asked its one
/// question and waits with its first resource, for the project "Imported" ([`imported_held`]). So
/// what the test does now falls before the adoption's last step, however slow the machine is.
/// Commit the transaction returned to let the adoption go on.
async fn paused_while_making(
    app: &App,
    adopter: &Client,
    ws: WorkspaceId,
    body: Value,
) -> (
    sqlx::Transaction<'static, sqlx::Postgres>,
    tokio::task::JoinHandle<(StatusCode, Value)>,
) {
    let (held, pid) = imported_held(app.inspect().clone(), ws).await;
    let adoption = adopt_later(adopter, body);
    while waiting_on(app, pid).await == 0 {
        assert!(
            !adoption.is_finished(),
            "the making waits for its project's lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    (held, adoption)
}

/// Lets an adoption of [`paused_while_making`] make the resource it waits with and pauses it again
/// at the next: a second hold queues behind that resource before `held` is let go.
async fn paused_one_later(
    app: &App,
    ws: WorkspaceId,
    mut held: sqlx::Transaction<'static, sqlx::Postgres>,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let next = tokio::spawn(imported_held(app.inspect().clone(), ws));
    until_waiting(app, pid, 2).await;
    held.commit().await.unwrap();
    let (held, pid) = next.await.unwrap();
    until_waiting(app, pid, 1).await;
    held
}

/// Waits until an adoption of `ws` under way has made `n` resources.
async fn until_made(
    app: &App,
    ws: WorkspaceId,
    adoption: &tokio::task::JoinHandle<(StatusCode, Value)>,
    n: i64,
) {
    use std::time::Duration;
    let give_up = tokio::time::Instant::now() + Duration::from_mins(10);
    while progress(app, ws).await.0 < n {
        assert!(!adoption.is_finished(), "the adoption ended first");
        assert!(tokio::time::Instant::now() < give_up);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The scheduled run takes the due places one after another, and a place being adopted no longer
/// stops it: the place's claim does not wait, the place stays due, and the run goes on to the next
/// place and ends while the adoption is still under way. A person's scan of that place answers 409
/// `adoption_under_way` at once. Control: the run after the adoption scans the place. Both places
/// are of one team: the run's loop is the same for every team, and a run over every team would scan
/// the places of the tests running alongside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_place_being_adopted_never_holds_back_the_scheduled_scans() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "held").await;
    let (held, next) = (place("held"), place("next"));
    let inventory = Inventory::assemble(0, 0, Vec::new(), units("h", 200));
    fake().script(
        ws,
        &held,
        "Held box",
        vec![Step::Inventory(Box::new(inventory))],
    );
    fake().script(ws, &next, "Next box", vec![Step::Fixture("small-server")]);
    scan_ok(&mut alice, &held).await;
    scan_ok(&mut alice, &next).await;
    // Both are due, the held place first (its last scan is the older).
    age_scans(&app, ws, &held, 120).await;
    age_scans(&app, ws, &next, 60).await;
    let all = ids_of(&mut alice, &held, "unit:h").await;
    assert_eq!(all.len(), 200);
    make_imported(&mut alice).await;
    let (paused, adoption) = paused_while_making(&app, &alice, ws, json!({ "items": all })).await;

    let job = app.jobs.handler("discovery.scan_due").unwrap();
    let payload = json!({ "workspace": ws.to_string() });
    let outcome = tokio::time::timeout(super::GIVE_UP, job.run(payload.clone()))
        .await
        .expect("the run ended, not waited for the held place");
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    assert!(
        !adoption.is_finished(),
        "the run ended while the adoption was still under way"
    );
    assert_eq!(
        scan_rows(&app, ws, &next).await,
        ["ok", "ok"],
        "the next place was scanned"
    );
    assert_eq!(
        scan_rows(&app, ws, &held).await,
        ["ok"],
        "the held place was skipped"
    );
    assert_eq!(place_lock_waiters(&app, ws, &held).await, 0);

    // A person's scan of the held place: refused at once. The adoption is paused until then, so an
    // answer that waited for it would never come.
    let (status, body) = tokio::time::timeout(super::GIVE_UP, scan(&mut alice, &held))
        .await
        .expect("answered at once, not once the adoption was done");
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "adoption_under_way", "{body}");
    assert_eq!(body["retryable"], true, "{body}");
    assert!(!adoption.is_finished(), "while the adoption was under way");
    paused.commit().await.unwrap();

    // Control: once the adoption is done, the next run scans the held place.
    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(matches!(
        job.run(payload).await,
        ever_one_plugin_api::JobOutcome::Done
    ));
    assert_eq!(scan_rows(&app, ws, &held).await, ["ok", "ok"]);
}

/// A scan's answer waits for its place at most `scan_lock_wait_seconds` (1 s here). An adoption of
/// the place that began after the scan was claimed holds the place for as long as it takes; the
/// scan is then closed as failed with `adoption_under_way`, nothing of its answer is stored, and
/// the request answers 409 while the adoption is still under way. Control: once the adoption is
/// done, the place scans again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scans_answer_waits_for_its_place_only_so_long() {
    use std::time::Duration;
    let settings = json!({
        "discovery-fake": { "enabled": true, "places": [] },
        "discovery": { "on_demand_interval_seconds": 0, "scan_lock_wait_seconds": 1 }
    });
    let Some(app) = app_with(URL, settings).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "lock-wait").await;
    let box_ = place("lock-wait");
    let inventory = Inventory::assemble(0, 0, Vec::new(), units("w", 200));
    // The second scan's answer comes when the test opens the gate.
    let gate = Gate::new();
    fake().script(
        ws,
        &box_,
        "Box",
        vec![
            Step::Inventory(Box::new(inventory.clone())),
            Step::Held(
                gate.clone(),
                Box::new(Step::Inventory(Box::new(inventory.clone()))),
            ),
            Step::Inventory(Box::new(inventory)),
        ],
    );
    scan_ok(&mut alice, &box_).await;
    let all = ids_of(&mut alice, &box_, "unit:w").await;
    assert_eq!(all.len(), 200);
    make_imported(&mut alice).await;

    let scanning = {
        let (mut caller, box_) = (twin(&alice), box_.clone());
        tokio::spawn(async move { scan(&mut caller, &box_).await })
    };
    let give_up = tokio::time::Instant::now() + super::GIVE_UP;
    while scan_rows(&app, ws, &box_).await.first().map(String::as_str) != Some("running") {
        assert!(
            tokio::time::Instant::now() < give_up,
            "the scan was claimed"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // An adoption after the claim: it holds the place, paused while it makes the first of 200
    // resources. Then the place answers the scan.
    let (held, adoption) = paused_while_making(&app, &alice, ws, json!({ "items": all })).await;
    assert!(
        place_lock(&app, ws, &box_).await.is_some(),
        "the adoption holds the place"
    );
    gate.open();
    let (status, body) = tokio::time::timeout(super::GIVE_UP, scanning)
        .await
        .expect("the scan answered, not waited for the adoption")
        .unwrap();
    assert!(
        !adoption.is_finished(),
        "the scan answered while the adoption was still under way"
    );
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "adoption_under_way", "{body}");
    assert_eq!(
        scan_rows(&app, ws, &box_).await,
        ["adoption_under_way", "ok"],
        "the scan was closed as failed"
    );

    // Control: once the adoption is done, the place scans again.
    held.commit().await.unwrap();
    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    scan_ok(&mut alice, &box_).await;
}

/// Adopts `items` as `client` while the adoptions under way are paused: a refusal that waited for
/// them would never come.
async fn adopt_at_once(client: &mut Client, items: &[&String]) -> (StatusCode, Value) {
    tokio::time::timeout(
        super::GIVE_UP,
        client.call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": items })),
        ),
    )
    .await
    .expect("answered at once, not once an adoption under way was done")
}

/// A team has at most two adoptions under way at once (the setting `adoptions_per_workspace`), and
/// the server at most `adoptions_at_once` (2 here) for all teams together. One more is refused at
/// once with 409 `too_many_adoptions`, retryable, holding nothing: its place is not taken and
/// nothing is made. Control: once one of the two is done, the team's third adopts; once both are,
/// the other team's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_third_adoption_of_a_team_at_once_is_refused_at_once() {
    let settings = json!({
        "discovery-fake": { "enabled": true, "places": [] },
        "discovery": { "on_demand_interval_seconds": 0, "adoptions_at_once": 2 }
    });
    // Two adoptions at once: discovery keeps them to a third of its pool (three connections each),
    // so its pool needs six. Under `ONE_DB_ROLES=isolated` the pool is exactly this one; under
    // `off` it is the app's own pool, and the pause below takes one more.
    let Some(app) = app_with_pool(URL, settings, 8).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "in-flight").await;
    let boxes: Vec<String> = (0..3).map(|_| place("in-flight")).collect();
    let mut nginx = Vec::new();
    for box_ in &boxes {
        fake().script(ws, box_, "Shop box", vec![Step::Fixture("small-server")]);
        scan_ok(&mut alice, box_).await;
        nginx.push(item_id(&mut alice, box_, "unit:nginx.service").await);
    }
    // Another team's place, to meet the server's limit.
    let (mut carol, theirs) = owner(&app, "in-flight-other").await;
    let other = place("in-flight-other");
    fake().script(
        theirs,
        &other,
        "Other box",
        vec![Step::Fixture("small-server")],
    );
    scan_ok(&mut carol, &other).await;
    let other_nginx = item_id(&mut carol, &other, "unit:nginx.service").await;

    // Two adoptions of the team, each paused while it makes its resource, holding its place.
    make_imported(&mut alice).await;
    let (mut held, first) =
        paused_while_making(&app, &alice, ws, json!({ "items": [nginx[0]] })).await;
    let second = adopt_later(&alice, json!({ "items": [nginx[1]] }));
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    until_waiting(&app, pid, 2).await;
    for box_ in &boxes[..2] {
        assert!(
            place_lock(&app, ws, box_).await.is_some(),
            "both hold their places"
        );
    }
    let (status, body) = adopt_at_once(&mut alice, &[&nginx[2]]).await;
    assert!(
        !first.is_finished() && !second.is_finished(),
        "refused while both were under way"
    );
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "too_many_adoptions", "{body}");
    assert_eq!(body["retryable"], true, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.contains("this team has 2 adoptions under way")),
        "{body}"
    );
    assert_eq!(
        place_lock(&app, ws, &boxes[2]).await,
        None,
        "its place was never taken"
    );
    // The server's limit: another team's adoption is refused as well.
    let (status, body) = adopt_at_once(&mut carol, &[&other_nginx]).await;
    assert!(!first.is_finished() && !second.is_finished());
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "too_many_adoptions", "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.contains("2 adoptions are under way on this server")),
        "{body}"
    );
    assert_eq!(item(&mut alice, &nginx[2]).await["adopted"], false);
    assert_eq!(item(&mut carol, &other_nginx).await["adopted"], false);
    assert_eq!(progress(&app, theirs).await, (0, 0), "nothing made");

    // Control: once one of the two is done, the team's third adopts.
    held.commit().await.unwrap();
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(adopt_all(&mut alice, &[nginx[2].clone()]).await.len(), 1);
    // And once both are, the other team's.
    let (status, body) = second.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(adopt_all(&mut carol, &[other_nginx]).await.len(), 1);
}

/// How many sessions wait for something the session `pid` holds.
async fn waiting_on(app: &App, pid: i32) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
    )
    .bind(pid)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// A client that speaks with a fresh API key of `client`'s person (no scopes: all their role).
async fn with_key(app: &App, client: &mut Client) -> Client {
    let (status, issued) = client
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "adopter" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    robot
}

/// An adoption paused in its last step, at its first question. Made with an API key, an adoption
/// asks in its last step whether the key is still alive, which reads the keys table; the test locks
/// that table once the adoption has made its first resource (the making asked its one question
/// before that), so the last step waits there with all `live` resources of `ws` made and nothing
/// more recorded. Commit the transaction returned to let it go on.
async fn paused_in_last_step(
    app: &App,
    robot: &Client,
    ws: WorkspaceId,
    body: Value,
    live: i64,
) -> (
    sqlx::Transaction<'static, sqlx::Postgres>,
    tokio::task::JoinHandle<(StatusCode, Value)>,
) {
    use std::time::Duration;
    let before = progress(app, ws).await.0;
    let adoption = adopt_later(robot, body);
    until_made(app, ws, &adoption, before + 1).await;
    let mut held = app.inspect().begin().await.unwrap();
    sqlx::query("LOCK TABLE one_api_keys IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let give_up = tokio::time::Instant::now() + Duration::from_mins(10);
    while progress(app, ws).await.0 < live || waiting_on(app, pid).await == 0 {
        assert!(
            !adoption.is_finished(),
            "the last step waits for its question"
        );
        assert!(tokio::time::Instant::now() < give_up);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    (held, adoption)
}

/// The last step asks whether its person may still adopt (and whether the project is still there)
/// before it locks the items. Each question takes a pooled connection of its own, and the step's
/// transaction has no id until its first row lock, so however long a question waits, no durable
/// consumer is held back. The adoption is paused at its first question: meanwhile the adoption's
/// transaction holds the place with no transaction id, and none of the chosen items is locked.
/// Control: let go, it records all 200. It runs alone (the pause locks a table every app shares).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_step_asks_its_questions_before_it_locks_the_items() {
    let Some(app) = app_alone(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "asks-first").await;
    let box_ = place("asks-first");
    let inventory = Inventory::assemble(0, 0, Vec::new(), units("q", 200));
    fake().script(ws, &box_, "Box", vec![Step::Inventory(Box::new(inventory))]);
    scan_ok(&mut alice, &box_).await;
    let all = ids_of(&mut alice, &box_, "unit:q").await;
    assert_eq!(all.len(), 200);
    let robot = with_key(&app, &mut alice).await;

    let (held, adoption) =
        paused_in_last_step(&app, &robot, ws, json!({ "items": all }), 200).await;
    assert_eq!(
        progress(&app, ws).await,
        (200, 0),
        "all made, none recorded"
    );
    assert_eq!(
        place_lock(&app, ws, &box_).await,
        Some(None),
        "the adoption holds its place, with no transaction id, while it asks"
    );
    let mut probe = app.inspect().begin().await.unwrap();
    let locked =
        sqlx::query("SELECT id FROM p_discovery.items WHERE id = ANY($1) FOR UPDATE NOWAIT")
            .bind(&all)
            .fetch_all(&mut *probe)
            .await;
    assert!(
        locked.as_ref().is_ok_and(|rows| rows.len() == 200),
        "no chosen item is locked yet: {:?}",
        locked.err()
    );
    probe.rollback().await.unwrap();
    assert!(!adoption.is_finished());
    held.commit().await.unwrap();

    // Control: the step goes on and records all 200.
    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["adoptions"].as_array().unwrap().len(), 200);
    assert_eq!(progress(&app, ws).await, (200, 200));
}

/// A project that goes between an adoption's first step and its last would leave the resources made
/// in a project that is gone. The last step looks again and refuses with its own reason, 409
/// `project_gone` (not `plan_changed`: planning again would not help): nothing is recorded, and
/// every resource made is removed again. Neither the custom environment that holds the resources
/// nor (since spec 022 / H01, Q-H01-9) the project can be deleted meanwhile (409 `not-empty`), so
/// the project is removed from the database, as a deletion from before that rule did. The adoption
/// is paused at the last step's first question, so the removal falls between the making and the
/// questions. Control: adopted again, the items go to a fresh "Imported". It runs alone (the pause
/// locks a table every app shares).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_deleted_while_an_adoption_is_made_refuses_it_and_leaves_nothing_live() {
    let Some(app) = app_alone(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "home-gone").await;
    let box_ = place("home-gone");
    let mut many = units("g", 200);
    many.push(Item::new("unit", "first.service", "first".to_owned()));
    let inventory = Inventory::assemble(0, 0, Vec::new(), many);
    fake().script(ws, &box_, "Box", vec![Step::Inventory(Box::new(inventory))]);
    scan_ok(&mut alice, &box_).await;
    let all = ids_of(&mut alice, &box_, "unit:g").await;
    assert_eq!(all.len(), 200);
    // "Imported" (made by a first adoption) and a custom environment of it.
    let first = item_id(&mut alice, &box_, "unit:first.service").await;
    adopt_all(&mut alice, &[first]).await;
    let (status, staging) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": "imported", "name": "staging" })),
        )
        .await;
    assert!(status.is_success(), "{staging}");
    let staging = staging["id"].as_str().unwrap().to_owned();
    let robot = with_key(&app, &mut alice).await;

    let (held, adoption) = paused_in_last_step(
        &app,
        &robot,
        ws,
        json!({ "items": all, "project": "imported", "environment": "staging" }),
        201,
    )
    .await;
    assert_eq!(
        progress(&app, ws).await,
        (201, 1),
        "all 200 made, none recorded yet"
    );
    // The environment holds them: it cannot be deleted.
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/resources/environments/{staging}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("not-empty"), "{body}");
    // Nor can the project (spec 022 / H01, Q-H01-9): the 200 made and the first adoption's one.
    let (status, body) = alice
        .call(
            Method::DELETE,
            "/v1/projects/imported?confirm=imported",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string()
            .contains("not-empty: `imported` still holds 201 resources (201 adopted)"),
        "{body}"
    );
    // A project can still go some other way (deleted before that rule, or from the database by
    // hand): its row is removed here as the deletion removes it, and the last step must notice.
    let gone = sqlx::query(
        "DELETE FROM p_projects.projects WHERE workspace_id = $1 AND slug = 'imported'",
    )
    .bind(ws.to_string())
    .execute(app.inspect())
    .await
    .unwrap();
    assert_eq!(gone.rows_affected(), 1);
    assert!(
        !adoption.is_finished(),
        "deleted before the last step's questions"
    );
    held.commit().await.unwrap();

    let (status, body) = adoption.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "project_gone", "{body}");
    assert_eq!(
        body["title"], "The project or environment is gone",
        "{body}"
    );
    assert_eq!(body["retryable"], false, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.contains("`imported`") && d.contains("was deleted")),
        "{body}"
    );
    assert_eq!(
        progress(&app, ws).await,
        (1, 1),
        "nothing more recorded, and nothing it made live"
    );
    let removed = adopted_rows(&app, ws)
        .await
        .into_iter()
        .filter(|(_, gone)| *gone)
        .count();
    assert_eq!(removed, 200, "what it made was removed");
    for id in &all {
        assert_eq!(item(&mut alice, id).await["adopted"], false);
    }

    // Control: adopted again, the items go to a fresh "Imported".
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": all })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["adoptions"].as_array().unwrap().len(), 200);
    assert!(
        body["adoptions"][0]["project"]
            .as_str()
            .is_some_and(|p| p.starts_with("imported")),
        "{body}"
    );
    assert_eq!(progress(&app, ws).await, (201, 201));
}

/// A scan refused at its claim names what holds the place. While another scan of the place is being
/// claimed (the test holds the place's lock as a claim does, for a moment, before its row says it
/// runs) the answer is 409 `scan_running`, not `adoption_under_way`: no adoption marks the place.
/// (While an adoption holds it, the answer is `adoption_under_way`:
/// `a_place_being_adopted_never_holds_back_the_scheduled_scans`.) Control: once the place is free,
/// the scan goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_refused_at_its_claim_names_what_holds_the_place() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "claimed").await;
    let box_ = place("claimed");
    fake().script(ws, &box_, "Box", vec![Step::Fixture("small-server")]);
    let mut claim = app.inspect().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("discovery:{ws}:fixture:{box_}"))
        .execute(&mut *claim)
        .await
        .unwrap();
    let (status, body) = scan(&mut alice, &box_).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "scan_running", "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.contains("a scan of this place") && !d.contains("adoption")),
        "{body}"
    );
    assert_eq!(fake().calls(ws, &box_), 0, "the place was not asked");
    claim.rollback().await.unwrap();
    // Control: the place is free, and the scan goes through.
    scan_ok(&mut alice, &box_).await;
}

// ── The `discovery.*` events in the notification catalogue ──────────────────────────────────────

/// A notification channel of `ws` for every member it may reach (written with SQL, as H17's own
/// tests do, until its actions exist).
async fn notify_channel(app: &App, ws: WorkspaceId, kind: &str) -> String {
    let id = format!("nch_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_notifications.channels (id, workspace_id, kind, name, config)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&id)
    .bind(ws.to_string())
    .bind(kind)
    .bind(format!("{kind} {id}"))
    .bind(json!({ "recipients": { "members_with_access": true } }))
    .execute(app.inspect())
    .await
    .unwrap();
    id
}

/// A team rule of `ws` sending what `matching` takes to `channels`.
async fn notify_rule(app: &App, ws: WorkspaceId, matching: Value, channels: &[&str]) {
    sqlx::query(
        "INSERT INTO p_notifications.rules (id, workspace_id, name, match, channel_ids)
         VALUES ($1, $2, 'test', $3, $4)",
    )
    .bind(format!(
        "nrl_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
    .bind(ws.to_string())
    .bind(matching)
    .bind(channels.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>())
    .execute(app.inspect())
    .await
    .unwrap();
}

/// Routes what was published, then sends the emails it queued: jobs run until no delivery of `ws`
/// is pending, and a delivery still pending at the end fails the test, so a stuck one never hides
/// behind a later "nothing was mailed".
async fn route(app: &App, ws: WorkspaceId) {
    app.drain_consumers().await;
    let mut pending = 0_i64;
    for _ in 0..super::looks(100) {
        app.drain_jobs().await;
        pending = sqlx::query_scalar(
            "SELECT count(*) FROM p_notifications.deliveries d
               JOIN p_notifications.notices n ON n.id = d.notice_id
              WHERE n.workspace_id = $1 AND d.status = 'pending'",
        )
        .bind(ws.to_string())
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if pending == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(pending, 0, "deliveries still pending after 10 s");
}

/// Hands the router, again, the stored `event_type` event of `ws` whose `key` is `key`, as a
/// redelivery would (decision 17): its notice exists, so nothing new is written.
async fn rehandle(app: &App, ws: WorkspaceId, event_type: &str, key: &str) {
    use sqlx::Row as _;
    let row = sqlx::query(
        "SELECT id, seq, topic, event_type, data, created_at FROM one_outbox
          WHERE topic = $1 AND event_type = $2 AND data->>'key' = $3",
    )
    .bind(format!("discovery:{ws}"))
    .bind(event_type)
    .bind(key)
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
    let router = app.consumer("notifications.router");
    assert!(router.wants(&event.event_type));
    router.handle(&event).await.unwrap();
}

/// How many notices, inbox items and deliveries `ws` has.
async fn written(app: &App, ws: WorkspaceId) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM p_notifications.notices WHERE workspace_id = $1),
                (SELECT count(*) FROM p_notifications.items WHERE workspace_id = $1),
                (SELECT count(*) FROM p_notifications.deliveries WHERE workspace_id = $1)",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// The actors of the notices of `ws` of `event_type`.
async fn actors(app: &App, ws: WorkspaceId, event_type: &str) -> Vec<Option<String>> {
    sqlx::query_scalar(
        "SELECT subject->>'actor' FROM p_notifications.notices
          WHERE workspace_id = $1 AND event_type = $2 ORDER BY occurred_at",
    )
    .bind(ws.to_string())
    .bind(event_type)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The titles of the notices of `ws` of `event_type`, sorted.
async fn notices(app: &App, ws: WorkspaceId, event_type: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT body->>'title' FROM p_notifications.notices
          WHERE workspace_id = $1 AND event_type = $2 ORDER BY 1",
    )
    .bind(ws.to_string())
    .bind(event_type)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The titles of the `discovery.*` items in `client`'s inbox, sorted.
async fn discovery_inbox(client: &mut Client) -> Vec<String> {
    let (status, body) = client.call(Method::GET, "/v1/notifications", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut titles: Vec<String> = body["items"]
        .as_array()
        .or_else(|| body.as_array())
        .unwrap()
        .iter()
        .filter(|i| {
            i["kind"]
                .as_str()
                .is_some_and(|k| k.starts_with("discovery."))
        })
        .map(|i| i["title"].as_str().unwrap().to_owned())
        .collect();
    titles.sort();
    titles
}

/// What was mailed to `email`, as text, once it holds `what`. A delivery is no longer pending once
/// its `mail.send` job is queued, and the mail is captured only when that job runs, here or in
/// another test's worker: so the wait looks for the mail itself.
async fn mailed_with(app: &App, client: &mut Client, email: &str, what: &str) -> String {
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    loop {
        app.drain_jobs().await;
        let mail = mailed(client, email).await;
        if mail.contains(what) || tokio::time::Instant::now() >= deadline {
            return mail;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// What was mailed to `email`, as text.
async fn mailed(client: &mut Client, email: &str) -> String {
    let (status, mail) = client
        .call(Method::GET, &format!("/v1/mail/captured?to={email}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{mail}");
    mail.to_string()
}

/// Scenario 4 (A-H59-6) through H17's router. A team's rule sends the `discovery` category to every
/// member's inbox and email. The place's first scan publishes its item events and tells nobody. The
/// next scan's new and changed items reach the owner and a viewer once, and never a guest, who
/// lacks `discovery:read`. A skipped probe never makes a gone notice; once the probe ran ok twice,
/// its item's notice is sent. None of these scans is crowded, so no scan tells a summary. An adopt
/// call of two items tells once, naming both, and a release tells; both reach the viewer, never the
/// guest, and name who acted. Controls: the guest's join, a team event declared with neither new
/// field, reaches the guest by email as it reaches everyone; routing again, or handing the router a
/// routed event again, writes nothing new.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one place's five scans and an adoption, each followed to who was told"
)]
async fn what_changed_after_the_first_scan_reaches_who_may_read_discovery_once() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "notices").await;
    let viewer_email = unique("notices-viewer");
    let mut viewer = join(&app, &mut alice, &viewer_email, "viewer").await;
    // What the viewer's join published is routed before any rule exists.
    route(&app, ws).await;
    let inbox = notify_channel(&app, ws, "in_app").await;
    let email = notify_channel(&app, ws, "email").await;
    notify_rule(
        &app,
        ws,
        json!({ "categories": ["discovery"] }),
        &[&inbox, &email],
    )
    .await;
    notify_rule(&app, ws, json!({ "events": ["member.*"] }), &[&email]).await;
    let guest_email = unique("notices-guest");
    let mut guest = join(&app, &mut alice, &guest_email, "guest").await;
    route(&app, ws).await;
    assert!(
        mailed_with(
            &app,
            &mut guest,
            &guest_email,
            "Someone joined the team as guest"
        )
        .await
        .contains("Someone joined the team as guest"),
        "control: a team event, declared with neither field, reaches the guest as before"
    );

    let box_ = place("notices");
    fake().script(
        ws,
        &box_,
        "Notices box",
        vec![
            Step::Fixture("small-server"),
            Step::Fixture("small-server-changed"),
            Step::Fixture("small-server-cache-gone"),
            Step::Fixture("small-server-engine-skipped"),
            Step::Fixture("small-server-cache-gone"),
        ],
    );

    // ── 1: the first scan publishes its item events and tells nobody ───────────────────────────
    let first = scan_ok(&mut alice, &box_).await;
    assert_eq!(first["first_scan"], true);
    route(&app, ws).await;
    let published: Vec<Value> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, _)| t == "discovery.item.found")
        .map(|(_, d)| d)
        .collect();
    assert_ne!(published, [] as [serde_json::Value; 0]);
    assert!(
        published
            .iter()
            .all(|d| d["first_scan"] == true && d["workspace_id"] == ws.to_string()),
        "{published:?}"
    );
    assert_eq!(
        notices(&app, ws, "discovery.item.found").await,
        [] as [String; 0]
    );
    assert_eq!(discovery_inbox(&mut alice).await, [] as [String; 0]);

    // ── 2: a new container and changed items: the owner and the viewer are told once ───────────
    let second = scan_ok(&mut alice, &box_).await;
    assert_eq!(second["found"], 1);
    route(&app, ws).await;
    let found = vec!["Found a new container: shop-worker-1".to_owned()];
    assert_eq!(notices(&app, ws, "discovery.item.found").await, found);
    // The app runs a newer image, and the stack lists the worker among its services.
    let mut changed: Vec<(String, Value)> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, _)| t == "discovery.item.changed")
        .map(|(_, d)| (d["key"].as_str().unwrap().to_owned(), d["changed"].clone()))
        .collect();
    changed.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        changed,
        vec![
            ("container:shop-app-1".to_owned(), json!(["image", "role"])),
            ("stack:shop".to_owned(), json!(["services"]))
        ],
        "what the second scan changed"
    );
    assert_eq!(
        notices(&app, ws, "discovery.item.changed").await,
        vec!["shop changed".to_owned(), "shop-app-1 changed".to_owned()]
    );
    let told = vec![
        "Found a new container: shop-worker-1".to_owned(),
        "shop changed".to_owned(),
        "shop-app-1 changed".to_owned(),
    ];
    assert_eq!(discovery_inbox(&mut alice).await, told);
    assert_eq!(discovery_inbox(&mut viewer).await, told);
    assert!(
        mailed_with(
            &app,
            &mut viewer,
            &viewer_email,
            "Found a new container: shop-worker-1"
        )
        .await
        .contains("Found a new container: shop-worker-1")
    );
    assert!(
        discovery_inbox(&mut guest).await.is_empty(),
        "a guest cannot read discovery"
    );
    assert!(
        !mailed(&mut guest, &guest_email)
            .await
            .contains("shop-worker-1")
    );

    // ── 3, 4: the cache is missing once, then its engine's probe is skipped ────────────────────
    scan_ok(&mut alice, &box_).await;
    scan_ok(&mut alice, &box_).await;
    route(&app, ws).await;
    let port = outbox(&app, ws)
        .await
        .into_iter()
        .find(|(t, d)| t == "discovery.item.gone" && d["key"] == "listener:tcp/127.0.0.1:6379")
        .map(|(_, d)| d["name"].as_str().unwrap().to_owned())
        .unwrap();
    assert_eq!(
        notices(&app, ws, "discovery.item.gone").await,
        vec![format!("{port} is gone")],
        "the listeners probe ran ok twice without the port; the skipped engine's container is \
         not gone"
    );

    // ── 5: the engine ran ok again without the cache: now it is gone, and said so ──────────────
    scan_ok(&mut alice, &box_).await;
    route(&app, ws).await;
    let mut gone = vec![format!("{port} is gone"), "shop-cache-1 is gone".to_owned()];
    gone.sort();
    assert_eq!(notices(&app, ws, "discovery.item.gone").await, gone);
    assert!(
        discovery_inbox(&mut viewer)
            .await
            .contains(&"shop-cache-1 is gone".to_owned())
    );
    assert_eq!(discovery_inbox(&mut guest).await, [] as [String; 0]);

    assert!(
        notices(&app, ws, "discovery.scan.finished")
            .await
            .is_empty(),
        "no scan was crowded or cut, so none tells a summary"
    );

    // ── adopt two items in one call, then release one ─────────────────────────────────────────
    let ids = vec![
        item_id(&mut alice, &box_, "unit:nginx.service").await,
        item_id(&mut alice, &box_, "stack:shop").await,
    ];
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": ids })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let adoptions = body["adoptions"].as_array().unwrap().clone();
    assert_eq!(adoptions.len(), 2);
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!(
                "/v1/discovery/adoptions/{}",
                adoptions[1]["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    route(&app, ws).await;
    let adopted = format!(
        "Adopted in place: {} and 1 more",
        adoptions[0]["name"].as_str().unwrap()
    );
    let released = format!("{} was released", adoptions[1]["name"].as_str().unwrap());
    assert_eq!(
        notices(&app, ws, "discovery.adopted").await,
        vec![adopted.clone()],
        "one notice for the call"
    );
    assert_eq!(
        notices(&app, ws, "discovery.released").await,
        vec![released.clone()]
    );
    let quiet: Vec<(Value, Value)> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, _)| t == "discovery.adopted")
        .map(|(_, d)| (d["count"].clone(), d["quiet"].clone()))
        .collect();
    assert_eq!(
        quiet,
        vec![(json!(2), json!(false)), (json!(2), json!(true))],
        "both are published, one tells"
    );
    let me = alice_account(&mut alice).await.as_str().unwrap().to_owned();
    assert_eq!(
        actors(&app, ws, "discovery.adopted").await,
        vec![Some(me.clone())]
    );
    assert_eq!(actors(&app, ws, "discovery.released").await, vec![Some(me)]);
    let viewer_sees = discovery_inbox(&mut viewer).await;
    assert!(
        viewer_sees.contains(&adopted) && viewer_sees.contains(&released),
        "{viewer_sees:?}"
    );
    assert!(
        discovery_inbox(&mut guest).await.is_empty(),
        "a guest hears of no adoption either"
    );

    // Routing again sends nothing new, and neither does handing the router a routed event again:
    // its notice is there already (decision 17).
    let before = discovery_inbox(&mut viewer).await;
    let stored = written(&app, ws).await;
    route(&app, ws).await;
    rehandle(&app, ws, "discovery.item.found", "container:shop-worker-1").await;
    assert_eq!(discovery_inbox(&mut viewer).await, before);
    assert_eq!(written(&app, ws).await, stored);
    assert_eq!(notices(&app, ws, "discovery.item.found").await, found);
}

/// The rule every test below routes by: the `discovery` category to every member's inbox.
async fn discovery_rule(app: &App, ws: WorkspaceId) {
    let inbox = notify_channel(app, ws, "in_app").await;
    notify_rule(app, ws, json!({ "categories": ["discovery"] }), &[&inbox]).await;
}

/// `count` units reported by the `units` probe, each running `version`.
fn unit_fleet(count: usize, version: usize) -> Inventory {
    let reports = vec![ProbeReport {
        id: "units".into(),
        version: 1,
        status: ProbeStatus::Ok,
        items: u32::try_from(count).unwrap(),
        took_ms: 1,
        note: None,
    }];
    let items = (0..count)
        .map(|n| {
            let mut unit = Item::new("unit", &format!("u{n:03}.service"), format!("u{n:03}"))
                .in_state(State::Running)
                .attr("exec", format!("/usr/bin/u{n:03} --v{version}"));
            "units".clone_into(&mut unit.probe);
            unit
        })
        .collect();
    Inventory::assemble(1, 1, reports, items)
}

/// `unit_fleet(count, version)`, the first `upto` of them running `version + 1`.
fn unit_fleet_changed(count: usize, version: usize, upto: usize) -> Inventory {
    let mut items = unit_fleet(count, version).items;
    for (n, unit) in items.iter_mut().enumerate().take(upto) {
        unit.attrs.insert(
            "exec".into(),
            json!(format!("/usr/bin/u{n:03} --v{}", version + 1)),
        );
    }
    let reports = unit_fleet(count, version).probes;
    Inventory::assemble(1, 1, reports, items)
}

/// A scan with up to 20 changes tells each and no summary; a scan with more tells none of them one
/// by one and one summary with the count, linking to the place; a scan past the outbox cap (200
/// item events) tells all its changes in that summary, those left out of the outbox included. Each
/// summary is told once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crowded_scan_tells_one_summary_and_a_calm_one_none() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "crowd").await;
    discovery_rule(&app, ws).await;
    let box_ = place("crowd");
    fake().script(
        ws,
        &box_,
        "Crowd box",
        vec![
            Step::Inventory(Box::new(unit_fleet(260, 1))),
            Step::Inventory(Box::new(unit_fleet_changed(260, 1, 20))),
            Step::Inventory(Box::new(unit_fleet_changed(260, 1, 41))),
            Step::Inventory(Box::new(unit_fleet(260, 3))),
        ],
    );
    scan_ok(&mut alice, &box_).await;

    // ── 20 changes: each tells, the scan does not ──────────────────────────────────────────
    let calm = scan_ok(&mut alice, &box_).await;
    assert_eq!(calm["changed"], 20);
    route(&app, ws).await;
    assert_eq!(notices(&app, ws, "discovery.item.changed").await.len(), 20);
    assert_eq!(
        notices(&app, ws, "discovery.scan.finished").await,
        [] as [String; 0]
    );

    // ── 21: none tells one by one, the scan tells the count ────────────────────────────────
    let crowded = scan_ok(&mut alice, &box_).await;
    assert_eq!(crowded["changed"], 21);
    route(&app, ws).await;
    assert_eq!(
        notices(&app, ws, "discovery.item.changed").await.len(),
        20,
        "the crowded scan's item events tell nobody"
    );
    assert_eq!(
        notices(&app, ws, "discovery.scan.finished").await,
        vec!["A scan found 21 changes".to_owned()]
    );

    // ── 260: past the cap, the summary tells every one ─────────────────────────────────────
    let all = scan_ok(&mut alice, &box_).await;
    assert_eq!(all["changed"], 260);
    route(&app, ws).await;
    let finished = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, d)| t == "discovery.scan.finished" && d["id"] == all["id"])
        .map(|(_, d)| d)
        .collect::<Vec<_>>();
    assert_eq!(finished[0]["events_omitted"], 60);
    assert_eq!(finished[0]["untold"], 260);
    assert_eq!(notices(&app, ws, "discovery.item.changed").await.len(), 20);
    let summaries = vec![
        "A scan found 21 changes".to_owned(),
        "A scan found 260 changes".to_owned(),
    ];
    assert_eq!(
        notices(&app, ws, "discovery.scan.finished").await,
        summaries
    );
    let inbox: Vec<String> = discovery_inbox(&mut alice)
        .await
        .into_iter()
        .filter(|t| t.starts_with("A scan found"))
        .collect();
    assert_eq!(inbox, summaries, "each summary once");
    let link: String = sqlx::query_scalar(
        "SELECT body->'links'->0->>'url' FROM p_notifications.notices
          WHERE workspace_id = $1 AND event_type = 'discovery.scan.finished' LIMIT 1",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(
        link.ends_with(&format!("/discovery/fixture/{box_}")),
        "{link}"
    );
}

/// `fleet` with each unit's `exposure` verdict as `verdict` gives it by the unit's number (none
/// when it gives none), and the info note `exposure.unread` on the units `unread` names.
fn exposed(
    fleet: Inventory,
    verdict: fn(usize) -> Option<&'static str>,
    unread: fn(usize) -> bool,
) -> Inventory {
    let mut items = fleet.items;
    for (n, unit) in items.iter_mut().enumerate() {
        if let Some(verdict) = verdict(n) {
            unit.attrs.insert("exposure".into(), json!(verdict));
        }
        if unread(n) {
            unit.note(Note::new(
                ever_one_discovery_api::exposure::UNREAD,
                Level::Info,
            ));
        }
    }
    Inventory::assemble(1, 1, fleet.probes, items)
}

/// A change of the exposure verdict alone is told only when it leaves proof (`private` to
/// `public`). The verdict appearing (an upgrade) or narrowing (`public` to `restricted`) is quiet,
/// and so is leaving proof for want of a read (`private` to `unknown` with `exposure.unread`): left
/// out of the scan's count of changes, and put in the outbox after what may tell. 225 quiet
/// changes, past the cap of 200, never push out a `found` or a change that tells, and nothing
/// untold makes the scan tell a summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_the_exposure_verdict_alone_tells_only_when_it_leaves_proof() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "verdict").await;
    discovery_rule(&app, ws).await;
    let box_ = place("verdict");
    // Ten proven private, five public, the rest with no verdict (an agent before it).
    let before = |n: usize| match n {
        0..5 | 10..15 => Some("private"),
        5..10 => Some("public"),
        _ => None,
    };
    // Five private become public (told), five unknown for want of a read (quiet), the five
    // public restricted (quiet), the rest get their first verdict (quiet), and one unit is new.
    let after = |n: usize| match n {
        0..5 => Some("public"),
        5..10 => Some("restricted"),
        _ => Some("unknown"),
    };
    let unread = |n: usize| (10..15).contains(&n);
    fake().script(
        ws,
        &box_,
        "Verdict box",
        vec![
            Step::Inventory(Box::new(exposed(unit_fleet(230, 1), before, |_| false))),
            Step::Inventory(Box::new(exposed(unit_fleet(231, 1), after, unread))),
        ],
    );
    scan_ok(&mut alice, &box_).await;
    let second = scan_ok(&mut alice, &box_).await;
    assert_eq!(
        (&second["found"], &second["changed"]),
        (&json!(1), &json!(5)),
        "the quiet changes are not counted"
    );
    route(&app, ws).await;
    assert_eq!(
        notices(&app, ws, "discovery.item.changed").await.len(),
        5,
        "only the verdicts that left proof"
    );
    assert_eq!(notices(&app, ws, "discovery.item.found").await.len(), 1);
    assert!(
        notices(&app, ws, "discovery.scan.finished")
            .await
            .is_empty(),
        "nothing untold"
    );
    let events: Vec<Value> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, d)| t.starts_with("discovery.item.") && d["scan"] == second["id"])
        .map(|(_, d)| d)
        .collect();
    assert_eq!(events.len(), 200, "the cap");
    let told: Vec<(&str, bool)> = events
        .iter()
        .filter(|d| d["quiet"] == false)
        .map(|d| {
            (
                d["name"].as_str().unwrap_or(""),
                d["changed"] == json!(["exposure"]),
            )
        })
        .collect();
    assert_eq!(told.len(), 6, "{told:?}");
    assert!(told.contains(&("u230", false)), "the found unit: {told:?}");
    let finished = outbox(&app, ws)
        .await
        .into_iter()
        .find(|(t, d)| t == "discovery.scan.finished" && d["id"] == second["id"])
        .map(|(_, d)| d)
        .unwrap();
    assert_eq!(
        (&finished["events_omitted"], &finished["untold"]),
        (&json!(31), &json!(0))
    );
}

/// The dedupe keys and states of the notices of `ws` of `event_type`, sorted.
async fn conditions(app: &App, ws: WorkspaceId, event_type: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT dedupe_key, state FROM p_notifications.notices
          WHERE workspace_id = $1 AND event_type = $2 ORDER BY 1",
    )
    .bind(ws.to_string())
    .bind(event_type)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// A crowd quiets only what was found or changed. A team whose one rule names `discovery.item.gone`
/// hears of each of 22 units torn down, in a scan whose 21 changes are crowded into one summary
/// (which that rule does not take), and of nothing else. When the 22 come back beside 21 new units,
/// the new ones are crowded, and each `back` tells and resolves its own `gone`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crowd_never_quiets_what_went_or_came_back() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "teardown").await;
    let inbox = notify_channel(&app, ws, "in_app").await;
    notify_rule(
        &app,
        ws,
        json!({ "events": ["discovery.item.gone"] }),
        &[&inbox],
    )
    .await;
    let box_ = place("teardown");
    fake().script(
        ws,
        &box_,
        "Teardown box",
        vec![
            Step::Inventory(Box::new(unit_fleet(43, 1))),
            Step::Inventory(Box::new(unit_fleet(21, 2))),
            Step::Inventory(Box::new(unit_fleet(21, 3))),
            Step::Inventory(Box::new(unit_fleet(64, 3))),
        ],
    );
    scan_ok(&mut alice, &box_).await;
    let missed = scan_ok(&mut alice, &box_).await;
    assert_eq!(missed["changed"], 21);
    assert_eq!(missed["gone"], 0, "a unit is gone at its second miss");

    // ── the teardown: 22 gone, each told, beside 21 crowded changes ────────────────────────
    let torn = scan_ok(&mut alice, &box_).await;
    assert_eq!(torn["changed"], 21);
    assert_eq!(torn["gone"], 22);
    route(&app, ws).await;
    let gone: Vec<String> = (21..43).map(|n| format!("u{n:03} is gone")).collect();
    assert_eq!(notices(&app, ws, "discovery.item.gone").await, gone);
    assert_eq!(
        discovery_inbox(&mut alice).await,
        gone,
        "the rule hears of each gone, and of nothing it does not name"
    );
    assert!(
        notices(&app, ws, "discovery.item.changed").await.is_empty(),
        "the crowded changes tell nobody one by one"
    );
    assert_eq!(
        notices(&app, ws, "discovery.scan.finished").await,
        vec!["A scan found 21 changes".to_owned(); 2]
    );

    // ── back beside 21 new units: each back tells and resolves its gone ────────────────────
    let back = scan_ok(&mut alice, &box_).await;
    assert_eq!(back["found"], 21);
    assert_eq!(back["back"], 22);
    route(&app, ws).await;
    assert!(
        notices(&app, ws, "discovery.item.found").await.is_empty(),
        "the crowded new units tell nobody one by one"
    );
    let opened = conditions(&app, ws, "discovery.item.gone").await;
    let resolved = conditions(&app, ws, "discovery.item.back").await;
    assert_eq!(resolved.len(), 22);
    assert!(
        opened.iter().all(|(_, state)| state == "open"),
        "{opened:?}"
    );
    assert!(
        resolved.iter().all(|(_, state)| state == "resolved"),
        "{resolved:?}"
    );
    assert_eq!(
        resolved.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        opened.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        "each back resolves its own gone"
    );
    assert_eq!(
        discovery_inbox(&mut alice).await,
        gone,
        "the rule takes no back"
    );
    assert_eq!(notices(&app, ws, "discovery.scan.finished").await.len(), 3);
}

/// A crowd's summary covers the item events it counts. A rule that names `discovery.item.found`
/// alone hears of a crowd of 21 new units through it; a rule that names `discovery.item.gone` alone
/// does not, since that summary counts no gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crowds_summary_reaches_the_rules_that_name_what_it_counts() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "covers").await;
    let inbox = notify_channel(&app, ws, "in_app").await;
    notify_rule(
        &app,
        ws,
        json!({ "events": ["discovery.item.found"] }),
        &[&inbox],
    )
    .await;
    let email = notify_channel(&app, ws, "email").await;
    notify_rule(
        &app,
        ws,
        json!({ "events": ["discovery.item.gone"] }),
        &[&email],
    )
    .await;
    let box_ = place("covers");
    fake().script(
        ws,
        &box_,
        "Covers box",
        vec![
            Step::Inventory(Box::new(unit_fleet(10, 1))),
            Step::Inventory(Box::new(unit_fleet(31, 1))),
        ],
    );
    scan_ok(&mut alice, &box_).await;
    let crowded = scan_ok(&mut alice, &box_).await;
    assert_eq!(crowded["found"], 21);
    route(&app, ws).await;
    let finished: Vec<Value> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, d)| t == "discovery.scan.finished" && d["id"] == crowded["id"])
        .map(|(_, d)| d)
        .collect();
    assert_eq!(finished[0]["covers"], json!(["discovery.item.found"]));
    assert!(
        notices(&app, ws, "discovery.item.found").await.is_empty(),
        "the crowd tells nobody one by one"
    );
    assert_eq!(
        discovery_inbox(&mut alice).await,
        vec!["A scan found 21 changes".to_owned()],
        "the rule on found hears of the crowd through its summary"
    );
    let mailed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_notifications.deliveries WHERE channel_id = $1")
            .bind(&email)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(
        mailed, 0,
        "the rule on gone takes no summary that counts no gone"
    );
}

/// A probe whose first look comes after the place's first scan (the engine was skipped then)
/// records what it finds and tells nobody, and marks an item that was already failing as found
/// failing, as a first scan does. In the same scan, a probe that looked before tells its new item
/// (the control), and once the engine has looked, its next new container tells.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probes_first_look_tells_nobody() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "look").await;
    discovery_rule(&app, ws).await;
    let box_ = place("look");
    let base = fixtures::named("small-server").unwrap();
    let mut look_items = base.items.clone();
    for item in &mut look_items {
        if item.key == "container:shop-cache-1" {
            item.state = State::Failed;
        }
    }
    let failing = Inventory::assemble(1, 1, base.probes.clone(), look_items);
    fake().script(
        ws,
        &box_,
        "Look box",
        vec![
            Step::Fixture("small-server-engine-skipped"),
            Step::Inventory(Box::new(failing)),
            Step::Fixture("small-server-changed"),
        ],
    );
    let first = scan_ok(&mut alice, &box_).await;
    assert_eq!(first["first_scan"], true);

    // ── the engine's first look ────────────────────────────────────────────────────────────
    let look = scan_ok(&mut alice, &box_).await;
    assert_eq!(look["first_scan"], false);
    route(&app, ws).await;
    let found: Vec<Value> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, d)| t == "discovery.item.found" && d["scan"] == look["id"])
        .map(|(_, d)| d)
        .collect();
    let engine: Vec<&Value> = found
        .iter()
        .filter(|d| d["key"] != "listener:tcp/127.0.0.1:6379")
        .collect();
    assert!(engine.len() >= 5, "{found:?}");
    assert!(
        engine
            .iter()
            .all(|d| d["first_look"] == true && d["quiet"] == true),
        "{engine:?}"
    );
    assert_eq!(
        notices(&app, ws, "discovery.item.found").await,
        vec!["Found a new listener: 127.0.0.1:6379".to_owned()],
        "the listeners probe had looked before: its new port tells"
    );
    let now = items(&mut alice, &box_, "").await;
    let codes = |key: &str| {
        by_key(&now, key).unwrap()["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["code"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert!(codes("container:shop-cache-1").contains(&"found.failed".to_owned()));
    assert!(
        !codes("container:shop-app-1").contains(&"found.failed".to_owned()),
        "control: a running container is not"
    );

    // ── after it: the engine's new container tells ─────────────────────────────────────────
    scan_ok(&mut alice, &box_).await;
    route(&app, ws).await;
    assert!(
        notices(&app, ws, "discovery.item.found")
            .await
            .contains(&"Found a new container: shop-worker-1".to_owned())
    );
}

/// The fields `discovery.item.noted` carries: an item event's, and what is noted: the note's code,
/// level and days, its stage and the stage it stepped down from, whether it only stepped down, and
/// this plugin's sentence for it.
fn noted_fields() -> Vec<String> {
    let mut fields = ITEM_EVENT_FIELDS.to_vec();
    fields.extend([
        "code",
        "level",
        "days",
        "stage",
        "from_stage",
        "restaged",
        "said",
    ]);
    sorted(&fields)
}

/// A certificate `name` that the `certificates` probe reports, carrying `notes`.
fn certificate(name: &str, notes: Vec<Note>) -> Item {
    let mut cert = Item::new("certificate", name, name).in_state(State::Running);
    "certificates".clone_into(&mut cert.probe);
    for note in notes {
        cert.note(note);
    }
    cert
}

/// The note of a certificate that ends in `days`.
fn ending(days: i64) -> Note {
    Note::new("certificate.expiring", Level::Warning).with("days", days)
}

/// `units` beside `certificates`, both probes ok.
fn with_certificates(units: Inventory, certificates: Vec<Item>) -> Inventory {
    let mut probes = units.probes;
    probes.push(ProbeReport {
        id: "certificates".into(),
        version: 1,
        status: ProbeStatus::Ok,
        items: u32::try_from(certificates.len()).unwrap(),
        took_ms: 1,
        note: None,
    });
    let mut items = units.items;
    items.extend(certificates);
    Inventory::assemble(1, 1, probes, items)
}

/// The `discovery.item.noted` events of `ws`, in order, as the router and the workflow triggers
/// receive them.
async fn noted_events(app: &App, ws: WorkspaceId) -> Vec<ever_one_core::Event> {
    use sqlx::Row as _;
    sqlx::query(
        "SELECT id, seq, topic, event_type, data, created_at FROM one_outbox
          WHERE topic = $1 AND event_type = 'discovery.item.noted' ORDER BY seq",
    )
    .bind(format!("discovery:{ws}"))
    .fetch_all(app.inspect())
    .await
    .unwrap()
    .iter()
    .map(|row| {
        ever_one_core::Event::new(
            ulid::Ulid::from_string(&row.get::<String, _>("id")).unwrap(),
            row.get::<i64, _>("seq").unsigned_abs(),
            row.get::<String, _>("topic"),
            row.get::<String, _>("event_type"),
            row.get::<time::OffsetDateTime, _>("created_at"),
            row.get::<Value, _>("data"),
        )
    })
    .collect()
}

/// The titles and severities of the notices of `ws` of `event_type`, by title.
async fn severities(app: &App, ws: WorkspaceId, event_type: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT body->>'title', severity FROM p_notifications.notices
          WHERE workspace_id = $1 AND event_type = $2 ORDER BY 1",
    )
    .bind(ws.to_string())
    .bind(event_type)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// Notes: a warning `noted` crowds; a critical one never, nor one with a stage (a certificate's
/// appearance, the only notice before it ends). A team whose one rule names `discovery.item.noted`
/// hears of a scan's 16 changes, its new certificate and its four new warning notes without a stage
/// (21, past the crowd of 20 only because the notes count) through one summary, which covers
/// `discovery.item.noted`, and of the certificate that ended and the new one that is already
/// ending, each on its own and as severe as its note. Every note still reaches the outbox, a
/// crowded one quiet, so a workflow sees each. The notes newly written are those of three changed
/// units and an unchanged one that now have no restart policy, of a new certificate that is already
/// ending and of a known one that ended. Controls: a note the unit carried at the first scan, an
/// `info` note and `port.public` are not noted, and neither the first scan nor a probe's first look
/// notes anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "two scans, each new note followed to the outbox, the summary and the rule"
)]
async fn warning_notes_crowd_into_one_summary_and_a_critical_or_staged_note_is_told_alone() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "noted").await;
    let inbox = notify_channel(&app, ws, "in_app").await;
    notify_rule(
        &app,
        ws,
        json!({ "events": ["discovery.item.noted"] }),
        &[&inbox],
    )
    .await;
    let box_ = place("noted");
    let mut calm = unit_fleet(30, 1);
    calm.items[5].note(Note::new("restart.none", Level::Warning));
    let first = with_certificates(calm, vec![certificate("base.example", Vec::new())]);
    let mut busy = unit_fleet_changed(30, 1, 16);
    busy.items[0].note(Note::new("backup.unknown", Level::Info));
    busy.items[1].note(Note::new("port.public", Level::Critical).with("port", "5432"));
    for n in [2, 3, 4, 5, 29] {
        busy.items[n].note(Note::new("restart.none", Level::Warning));
    }
    let second = with_certificates(
        busy,
        vec![
            certificate(
                "base.example",
                vec![Note::new("certificate.expired", Level::Critical)],
            ),
            certificate("shop.example", vec![ending(12)]),
        ],
    );
    // The `sites` probe's first look (it did not run at the first scan): its site is found with its
    // note, and nothing is noted.
    let mut probes = second.probes;
    probes.push(ProbeReport {
        id: "sites".into(),
        version: 1,
        status: ProbeStatus::Ok,
        items: 1,
        took_ms: 1,
        note: None,
    });
    let mut site = Item::new("site", "new.example", "new.example").in_state(State::Running);
    "sites".clone_into(&mut site.probe);
    site.note(Note::new("health.failing", Level::Warning));
    let mut reported = second.items;
    reported.push(site);
    let second = Inventory::assemble(1, 1, probes, reported);
    fake().script(
        ws,
        &box_,
        "Noted box",
        vec![
            Step::Inventory(Box::new(first)),
            Step::Inventory(Box::new(second)),
        ],
    );

    // ── the first scan stores the notes it found and notes nothing ─────────────────────────
    let one = scan_ok(&mut alice, &box_).await;
    assert_eq!(one["first_scan"], true);
    assert!(
        noted_events(&app, ws).await.is_empty(),
        "a first scan notes nothing"
    );
    let stored = items(&mut alice, &box_, "").await;
    assert_eq!(
        by_key(&stored, "unit:u005.service").unwrap()["notes"][0]["code"],
        "restart.none"
    );

    // ── the next: each new note reaches the outbox, the warnings quiet in the crowd ────────
    let two = scan_ok(&mut alice, &box_).await;
    assert_eq!((&two["found"], &two["changed"]), (&json!(2), &json!(16)));
    route(&app, ws).await;
    let looked = outbox(&app, ws)
        .await
        .into_iter()
        .find(|(t, d)| t == "discovery.item.found" && d["name"] == "new.example")
        .unwrap();
    assert_eq!(looked.1["first_look"], true, "{}", looked.1);
    let stored = items(&mut alice, &box_, "").await;
    let site = stored.iter().find(|i| i["name"] == "new.example").unwrap();
    assert_eq!(site["notes"][0]["code"], "health.failing");
    let noted = noted_events(&app, ws).await;
    let mut what: Vec<(String, String, bool)> = noted
        .iter()
        .map(|e| {
            (
                e.data["name"].as_str().unwrap().to_owned(),
                e.data["code"].as_str().unwrap().to_owned(),
                e.data["quiet"].as_bool().unwrap(),
            )
        })
        .collect();
    what.sort();
    let want: Vec<(String, String, bool)> = [
        ("base.example", "certificate.expired", false),
        ("shop.example", "certificate.expiring", false),
        ("u002", "restart.none", true),
        ("u003", "restart.none", true),
        ("u004", "restart.none", true),
        ("u029", "restart.none", true),
    ]
    .iter()
    .map(|(name, code, quiet)| ((*name).to_owned(), (*code).to_owned(), *quiet))
    .collect();
    assert_eq!(
        what, want,
        "each new note once, a warning without a stage quiet in the crowd, the critical and the \
         certificate's appearance not; never info, port.public, a kept note or a first look's"
    );
    for e in &noted {
        assert_eq!(keys(&e.data), noted_fields(), "{}", e.data);
        assert_eq!(
            e.data["quiet"],
            json!(e.data["level"] == "warning" && e.data["stage"].is_null()),
            "{}",
            e.data
        );
        assert_eq!(
            (
                &e.data["first_scan"],
                &e.data["restaged"],
                &e.data["from_stage"]
            ),
            (&json!(false), &json!(false), &Value::Null),
            "{}",
            e.data
        );
        assert_eq!(e.data["changed"], json!([e.data["code"]]));
    }
    let shop = noted
        .iter()
        .find(|e| e.data["name"] == "shop.example")
        .unwrap();
    assert_eq!(
        (&shop.data["days"], &shop.data["stage"], &shop.data["said"]),
        (
            &json!(12),
            &json!(14),
            &json!("the certificate ends in 12 days")
        )
    );
    let history = events_of(&app, &two).await;
    assert_eq!(history.iter().filter(|e| e.1 == "noted").count(), 6);

    // ── one summary for the crowd, which covers the warnings; the critical and the certificate
    //    told alone ─────────────────────────────────────────────────────────────────────────
    let finished: Vec<Value> = outbox(&app, ws)
        .await
        .into_iter()
        .filter(|(t, d)| t == "discovery.scan.finished" && d["id"] == two["id"])
        .map(|(_, d)| d)
        .collect();
    assert_eq!(
        (&finished[0]["untold"], &finished[0]["severity"]),
        (&json!(21), &json!("warning")),
        "16 changed, 1 found and 4 warning notes; never the critical one nor the certificate's"
    );
    assert_eq!(
        finished[0]["covers"],
        json!([
            "discovery.item.changed",
            "discovery.item.found",
            "discovery.item.noted"
        ])
    );
    let ended = "base.example: the certificate has ended".to_owned();
    let ending = "shop.example: the certificate ends in 12 days".to_owned();
    let summary = "A scan found 21 changes".to_owned();
    assert_eq!(
        severities(&app, ws, "discovery.item.noted").await,
        vec![
            (ended.clone(), "critical".to_owned()),
            (ending.clone(), "warning".to_owned())
        ],
        "the warnings without a stage tell nobody one by one; the critical and the certificate's \
         appearance do, each as severe as its note"
    );
    assert_eq!(
        severities(&app, ws, "discovery.scan.finished").await,
        vec![(summary.clone(), "warning".to_owned())]
    );
    assert_eq!(
        discovery_inbox(&mut alice).await,
        vec![summary, ended, ending],
        "the rule on noted hears of the crowd through its summary, and of the critical note and \
         the certificate on their own"
    );
    assert_eq!(
        notices(&app, ws, "discovery.item.changed").await,
        [] as [String; 0]
    );
    assert_eq!(
        notices(&app, ws, "discovery.item.found").await,
        [] as [String; 0]
    );
}

/// A certificate is told once, when it first comes within 21 days of its end; its later steps (to
/// 14, then from 14 straight to 3 days) tell nobody, so the count of notices stays one over three
/// scans. Each step is a `noted` with `restaged` and the stage it stepped down from, which the
/// `certificate.expiring` workflow trigger reads: `days: 7` fires once per certificate, at the step
/// to 7 days or under (the jump from 14 to 3 is that step), and `days: 21` at the appearance only
/// (`days` is one of the steps). A certificate already ending at the place's first scan is never
/// told; only its later steps fire. The notice's summary is the whole sentence, so a cut title
/// leaves it readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "four scans of two certificates, each followed to the notices and the trigger"
)]
async fn a_certificate_is_told_once_as_it_nears_its_end_and_its_steps_start_workflows() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "expiring").await;
    discovery_rule(&app, ws).await;
    let box_ = place("expiring");
    let walk = |a: i64, b: Option<i64>| {
        with_certificates(
            unit_fleet(1, 1),
            vec![
                certificate("a.example", vec![ending(a)]),
                certificate("b.example", b.map(ending).into_iter().collect()),
            ],
        )
    };
    fake().script(
        ws,
        &box_,
        "Expiring box",
        vec![
            Step::Inventory(Box::new(walk(10, None))),
            Step::Inventory(Box::new(walk(9, Some(20)))),
            Step::Inventory(Box::new(walk(6, Some(13)))),
            Step::Inventory(Box::new(walk(6, Some(2)))),
        ],
    );

    // ── 1: a.example is already ending: stored, noted on no first scan ─────────────────────
    let first = scan_ok(&mut alice, &box_).await;
    assert_eq!(first["first_scan"], true);
    assert_eq!(
        noted_events(&app, ws).await,
        [] as [ever_one_core::Event; 0]
    );
    let stored = items(&mut alice, &box_, "").await;
    let a = stored.iter().find(|i| i["name"] == "a.example").unwrap();
    assert_eq!(a["notes"][0]["code"], "certificate.expiring");
    assert_eq!(a["notes"][0]["data"]["days"], 10);

    // ── 2: b.example comes within 21 days and is told; a.example stays in its stage ────────
    scan_ok(&mut alice, &box_).await;
    route(&app, ws).await;
    let told = vec!["b.example: the certificate ends in 20 days".to_owned()];
    assert_eq!(notices(&app, ws, "discovery.item.noted").await, told);
    let summary: String = sqlx::query_scalar(
        "SELECT body->>'summary' FROM p_notifications.notices
          WHERE workspace_id = $1 AND event_type = 'discovery.item.noted'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        summary, "the certificate ends in 20 days",
        "the whole sentence"
    );

    // ── 3 and 4: the steps tell nobody ─────────────────────────────────────────────────────
    for _ in 0..2 {
        scan_ok(&mut alice, &box_).await;
        route(&app, ws).await;
        assert_eq!(
            notices(&app, ws, "discovery.item.noted").await,
            told,
            "the count of notices stays one"
        );
    }
    assert_eq!(discovery_inbox(&mut alice).await, told);
    let noted = noted_events(&app, ws).await;
    let steps: Vec<(String, Value, Value, Value, Value)> = noted
        .iter()
        .map(|e| {
            assert_eq!(keys(&e.data), noted_fields());
            assert_eq!(e.data["restaged"], json!(!e.data["from_stage"].is_null()));
            (
                e.data["name"].as_str().unwrap().to_owned(),
                e.data["days"].clone(),
                e.data["stage"].clone(),
                e.data["from_stage"].clone(),
                e.data["quiet"].clone(),
            )
        })
        .collect();
    let step = |name: &str, days: i64, stage: i64, from: Value, quiet: bool| {
        (
            name.to_owned(),
            json!(days),
            json!(stage),
            from,
            json!(quiet),
        )
    };
    assert_eq!(
        steps,
        vec![
            step("b.example", 20, 21, Value::Null, false),
            step("a.example", 6, 7, json!(14), true),
            step("b.example", 13, 14, json!(21), true),
            step("b.example", 2, 3, json!(14), true),
        ]
    );
    let b_id = noted[0].data["id"].as_str().unwrap().to_owned();
    let history: Vec<String> = item(&mut alice, &b_id).await["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        history,
        ["noted", "noted", "noted", "found"],
        "newest first"
    );

    // ── the workflow trigger fires at the crossing its `days` names ────────────────────────
    let triggers = copy_of::<ever_one_flow_api::FlowTriggers>(&app, "discovery");
    let matcher = triggers
        .get("certificate.expiring")
        .unwrap()
        .matcher
        .unwrap();
    let fired = |filter: Value| -> Vec<(String, i64)> {
        noted
            .iter()
            .filter_map(|e| matcher.matches(&filter, e))
            .map(|f| {
                (
                    f.fields["name"].as_str().unwrap().to_owned(),
                    f.fields["days"].as_i64().unwrap(),
                )
            })
            .collect()
    };
    assert_eq!(
        fired(json!({ "days": 7 })),
        [
            ("a.example".to_owned(), 6_i64),
            ("b.example".to_owned(), 2_i64)
        ],
        "once per certificate, at the step to 7 days or under"
    );
    assert_eq!(
        fired(json!({ "days": 21 })),
        [("b.example".to_owned(), 20_i64)],
        "at the appearance; a.example was ending at the first scan"
    );
    assert_eq!(fired(json!({})).len(), 4, "without days, at each step");
    assert_eq!(fired(json!({ "days": 7, "place": box_ })).len(), 2);
    assert_eq!(
        fired(json!({ "place": "elsewhere" })),
        [] as [(String, i64); 0]
    );
    let run = matcher.matches(&json!({ "days": 3 }), &noted[3]).unwrap();
    assert_eq!(run.bucket, b_id);
    assert_eq!(run.fields["place"], json!(box_));
    assert_eq!(run.fields["said"], "the certificate ends in 2 days");
}

/// Whether the scan `scan` stored its digest (the place's next scan sends it, and the place may
/// answer "unchanged").
async fn stored_digest(app: &App, scan: &Value) -> bool {
    sqlx::query_scalar("SELECT digest IS NOT NULL FROM p_discovery.scans WHERE id = $1")
        .bind(scan["id"].as_str().unwrap())
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// A scan writes at most 100 notes, criticals first, and stores no digest, so the place's next scan
/// answers whole; that scan writes the other 30, none lost and none twice, and stores its digest
/// again. The 13 criticals are told one by one; the warnings make a crowd in each scan, told by its
/// summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_writes_at_most_100_notes_and_the_next_writes_the_rest() {
    let Some(app) = app_with(URL, quick()).await else {
        return;
    };
    let (mut alice, ws) = owner(&app, "notecap").await;
    discovery_rule(&app, ws).await;
    let box_ = place("notecap");
    let failing = || {
        let mut fleet = unit_fleet(130, 1);
        for (n, unit) in fleet.items.iter_mut().enumerate() {
            let level = if n % 10 == 9 {
                Level::Critical
            } else {
                Level::Warning
            };
            unit.note(Note::new("health.failing", level));
        }
        fleet
    };
    fake().script(
        ws,
        &box_,
        "Note cap box",
        vec![
            Step::Inventory(Box::new(unit_fleet(130, 1))),
            Step::Inventory(Box::new(failing())),
            Step::Inventory(Box::new(failing())),
        ],
    );
    let first = scan_ok(&mut alice, &box_).await;
    assert!(
        stored_digest(&app, &first).await,
        "control: a scan stores its digest"
    );

    // ── 130 new notes: 100 written, the 13 criticals among them ────────────────────────────
    let second = scan_ok(&mut alice, &box_).await;
    route(&app, ws).await;
    let written = noted_events(&app, ws).await;
    assert_eq!(written.len(), 100);
    let level = |e: &ever_one_core::Event| e.data["level"].as_str().unwrap().to_owned();
    assert_eq!(
        written.iter().filter(|e| level(e) == "critical").count(),
        13,
        "criticals first"
    );
    assert!(
        written
            .iter()
            .all(|e| e.data["quiet"] == json!(level(e) == "warning")),
        "the 87 warnings crowd; the criticals do not"
    );
    let told = severities(&app, ws, "discovery.item.noted").await;
    assert_eq!(told.len(), 13, "each critical told one by one");
    assert!(told.iter().all(|(_, s)| s == "critical"), "{told:?}");
    assert!(
        !stored_digest(&app, &second).await,
        "a scan that put a note off stores no digest"
    );
    let stored = items(&mut alice, &box_, "").await;
    let carrying = stored
        .iter()
        .filter(|i| i["notes"].as_array().is_some_and(|n| !n.is_empty()))
        .count();
    assert_eq!(carrying, 100, "a note put off is stored at the next scan");

    // ── the next scan writes the other 30, all warnings: a crowd of its own ────────────────
    let third = scan_ok(&mut alice, &box_).await;
    route(&app, ws).await;
    let all = noted_events(&app, ws).await;
    assert_eq!(all.len(), 130);
    let once: std::collections::BTreeSet<&str> =
        all.iter().map(|e| e.data["id"].as_str().unwrap()).collect();
    assert_eq!(once.len(), 130, "none lost, none written twice");
    assert!(
        all[100..]
            .iter()
            .all(|e| level(e) == "warning" && e.data["quiet"] == true)
    );
    assert_eq!(
        severities(&app, ws, "discovery.item.noted").await.len(),
        13,
        "the warnings tell nobody one by one"
    );
    assert_eq!(
        severities(&app, ws, "discovery.scan.finished").await,
        vec![
            ("A scan found 30 changes".to_owned(), "warning".to_owned()),
            ("A scan found 87 changes".to_owned(), "warning".to_owned()),
        ],
        "each crowd of warnings told by its scan's summary"
    );
    assert!(stored_digest(&app, &third).await);
}
