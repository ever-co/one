//! Durable programs end to end (spec 023: A-H02-7, A-H02-9): the reference program `hello.wave`
//! started by a route, read and signalled over the core routes, the actions (the console's Cancel
//! button), MCP, and live on the `programs:` topic with only the allow-listed fields; strangers see
//! nothing and a viewer may read but not cancel; and the engine's measures on `/metrics`. On the
//! assembled app and real Postgres.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::Row as _;

use super::{App, Client, app, join, unique};

/// A value planted in a program's state, which no event or view may carry.
const PLANTED: &str = "planted-note-5c1d";

impl App {
    /// Runs one program until it parks or ends: a test drives its own programs only (the
    /// database is shared with every other test's).
    pub(crate) async fn drive_program(&self, id: &str) {
        let engine = self.jobs.programs.as_ref().expect("the program engine");
        let id = ever_one_programs::ProgramId::parse(id).expect("a program id");
        engine.run_program(&id).await.expect("run the program");
    }
}

/// Starts `hello.wave` as `client`; returns its program id.
async fn wave(client: &mut Client) -> String {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/hello/waves",
            Some(json!({ "name": "ada", "note": PLANTED })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["program"].as_str().expect("a program id").to_owned()
}

async fn view(client: &mut Client, id: &str) -> Value {
    let (status, body) = client
        .call(Method::GET, &format!("/v1/programs/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The allow-list of an event type (spec 023 decision 13).
fn allowed(event_type: &str) -> &'static [&'static str] {
    ever_one_programs::EVENT_FIELDS
        .iter()
        .find(|(t, _)| *t == event_type)
        .map_or(&[], |(_, f)| *f)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn programs_reach_rest_actions_mcp_and_the_live_topic() {
    let Some(app) = app().await else { return };
    let cancel = tokio_util::sync::CancellationToken::new();
    let fanout = tokio::spawn(crate::fanout::run(
        app.assembled.state.pool.clone(),
        app.assembled.state.hub.clone(),
        app.assembled.projection.clone(),
        cancel.clone(),
    ));
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Waves" })))
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let mut live = app
        .assembled
        .state
        .hub
        .subscribe(&format!("programs:{team_id}"));
    super::until_listening(&app).await;

    // ── started by a route, parked for a person ────────────────────────────
    let id = wave(&mut alice).await;
    app.drive_program(&id).await;
    let shown = view(&mut alice, &id).await;
    assert_eq!(shown["status"], "waiting", "{shown}");
    assert_eq!(shown["wait_reason"], "human");
    assert_eq!(shown["kind"], "hello.wave");
    assert_eq!(shown["workspace_id"], team_id.as_str());
    assert_eq!(shown["signals"], json!(["cancel", "wake"]));
    assert_eq!(shown["last_error"], "wave back to ada");
    assert!(
        shown.get("state").is_none(),
        "a view never carries the state"
    );
    assert!(!shown.to_string().contains(PLANTED));
    let (status, listed) = alice
        .call(Method::GET, "/v1/programs?status=active", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == id.as_str()),
        "{listed}"
    );
    let (_, events) = alice
        .call(Method::GET, &format!("/v1/programs/{id}/events"), None)
        .await;
    let kinds: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(kinds, ["started", "human"], "{events}");

    // ── live, allow-listed (A-H02-7) ───────────────────────────────────────
    let delivery = tokio::time::timeout(super::GIVE_UP, live.recv())
        .await
        .expect("a transition")
        .expect("the topic stays open");
    match delivery {
        ever_one_realtime::Delivery::Event(e) => {
            assert!(e.event_type.starts_with("program."), "{e:?}");
            assert_eq!(e.data["id"], id.as_str());
            for key in e.data.as_object().unwrap().keys() {
                assert!(
                    allowed(&e.event_type).contains(&key.as_str()),
                    "{key} in {e:?}"
                );
            }
        }
        other @ ever_one_realtime::Delivery::Lagged { .. } => panic!("unexpected {other:?}"),
    }
    let stored = sqlx::query("SELECT event_type, data FROM one_outbox WHERE data->>'id' = $1")
        .bind(&id)
        .fetch_all(app.inspect())
        .await
        .unwrap();
    assert!(stored.len() >= 3, "started, parked, needs_human");
    for row in &stored {
        let (event_type, data): (String, Value) = (row.get("event_type"), row.get("data"));
        assert!(!data.to_string().contains(PLANTED), "{event_type}: {data}");
        for key in data.as_object().unwrap().keys() {
            assert!(
                allowed(&event_type).contains(&key.as_str()),
                "{key} in {event_type}"
            );
        }
    }
    // The known-good control: the subscribers' filter itself drops a planted field.
    let planted = ever_one_core::Event::new(
        ulid::Ulid::new(),
        1,
        format!("programs:{team_id}"),
        "program.transition",
        time::OffsetDateTime::now_utc(),
        json!({ "id": id, "status": "waiting", "state": { "note": PLANTED } }),
    );
    let redacted = app.assembled.projection.redact(planted).into_event();
    assert_eq!(redacted.data["id"], id.as_str());
    assert!(redacted.data.get("state").is_none(), "{:?}", redacted.data);

    // ── who may: strangers see nothing, a viewer reads but does not cancel ─
    let mut mallory = app.sign_in(&unique("mallory")).await;
    let (status, refused) = mallory
        .call(Method::GET, &format!("/v1/programs/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Word for word what a program that does not exist answers: nothing says it exists.
    assert_eq!(refused["detail"], format!("program {id}"), "{refused}");
    let ghost = format!("prg_{}", ulid::Ulid::new());
    let (status, missing) = mallory
        .call(Method::GET, &format!("/v1/programs/{ghost}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["detail"], format!("program {ghost}"));
    let (status, _) = mallory
        .call(
            Method::POST,
            &format!("/v1/programs/{id}/signal/cancel"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let mut vera = join(&app, &mut alice, &unique("vera"), "viewer").await;
    view(&mut vera, &id).await;
    let (status, body) = vera
        .call(
            Method::POST,
            &format!("/v1/programs/{id}/signal/cancel"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/programs/{id}/signal/restart"),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an undeclared signal: {body}"
    );
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/programs/{id}/signal/cancel"),
            Some(json!({ "reason": "x".repeat(501) })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a reason is bounded: {body}"
    );

    // ── cancel over REST: compensation runs, the reason is audited ─────────
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/programs/{id}/signal/cancel"),
            Some(json!({ "reason": "changed my mind" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drive_program(&id).await;
    let ended = view(&mut alice, &id).await;
    assert_eq!(ended["status"], "canceled", "{ended}");
    let (_, events) = alice
        .call(Method::GET, &format!("/v1/programs/{id}/events"), None)
        .await;
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["label"] == "wave_off"),
        "the compensation ran: {events}"
    );
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM one_audit WHERE action = 'programs.signal' AND target = $1",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(reason.as_deref(), Some("changed my mind"));

    // ── the same function behind the action (the console's Cancel) and MCP ─
    let by_action = wave(&mut alice).await;
    app.drive_program(&by_action).await;
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/programs.cancel",
            Some(json!({ "input": { "id": by_action } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drive_program(&by_action).await;
    assert_eq!(view(&mut alice, &by_action).await["status"], "canceled");

    let by_mcp = wave(&mut alice).await;
    app.drive_program(&by_mcp).await;
    let rpc = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let (status, _) = alice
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
    assert_eq!(status, StatusCode::OK);
    alice
        .call(
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
        )
        .await;
    let (_, called) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                2,
                "tools/call",
                json!({ "name": "programs__cancel", "arguments": { "id": by_mcp } }),
            )),
        )
        .await;
    assert_eq!(called["result"]["isError"], false, "{called}");
    app.drive_program(&by_mcp).await;
    assert_eq!(view(&mut alice, &by_mcp).await["status"], "canceled");

    // ── a person answers: `wake` resumes the step that asked ───────────────
    let answered = wave(&mut alice).await;
    app.drive_program(&answered).await;
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/programs.signal",
            Some(json!({ "input": { "id": answered, "name": "wake" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drive_program(&answered).await;
    let done = view(&mut alice, &answered).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["outcome"], json!({ "waved": "ada" }));

    // ── another workspace's action context does not reach it ───────────────
    let (_, other) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": "Elsewhere" })),
        )
        .await;
    assert!(other["id"].is_string(), "{other}");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/actions/programs.get",
            Some(json!({ "input": { "id": answered } })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the action runs in the active workspace"
    );

    // ── the measures on `/metrics`: the gauges, and the steps this process ran ─────────────────
    let response = tower::ServiceExt::oneshot(
        app.assembled.router.clone(),
        axum::http::Request::builder()
            .uri("/metrics")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let metrics = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let metrics = String::from_utf8_lossy(&metrics);
    for line in [
        "# TYPE one_programs_running gauge",
        "# TYPE one_programs_waiting gauge",
        "# TYPE one_programs_overdue gauge",
        "one_program_step_seconds_count{kind=\"hello.wave\",label=\"start\"}",
        "one_program_lease_delay_seconds_count ",
        "one_program_leases_expired_total ",
    ] {
        assert!(metrics.contains(line), "`{line}` on /metrics:\n{metrics}");
    }

    cancel.cancel();
    let _ = fanout.await;
}
