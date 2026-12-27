//! The adapter contract on protocol fakes of the pinned `OpenHands` (agent-server 1.55.1) and
//! `OpenClaw` (2026.10.6, Gateway protocol 4) — spec 016 A5-9, A5-10. The real-process runs of
//! Claude Code, the Agent SDK and Codex are the container e2e (`tests/runtimes.rs`).

#![allow(
    clippy::needless_pass_by_value,
    clippy::default_trait_access,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::items_after_statements,
    reason = "tests read as scenarios"
)]

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{assign, harness_with};
use ever_one_instance_agent::adapters::ToolBus;
use ever_one_instance_agent::adapters::openclaw::{
    CommandRunner, OpenClawAdapter, OpenClawOptions,
};
use ever_one_instance_agent::adapters::openhands::{OpenHandsAdapter, OpenHandsOptions};
use ever_one_instance_proto::routes::RuntimeKind;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

const MIN: Duration = Duration::from_millis(200);

/// A deferred handle to the supervisor (the fakes play the harness's MCP client).
#[derive(Clone, Default)]
struct Bus(Arc<Mutex<Option<Arc<dyn ToolBus>>>>);

impl Bus {
    async fn call(&self, run: &str, tool: &str, args: Value) -> Result<Value, String> {
        let bus = self.0.lock().unwrap().clone().expect("connected");
        bus.call(run, tool, args).await
    }
}

async fn serve(router: Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    port
}

// ── OpenHands ──────────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct OhState {
    requests: Vec<Value>,
    confirmations: Vec<Value>,
    events: HashMap<String, mpsc::Receiver<Value>>,
    senders: HashMap<String, mpsc::Sender<Value>>,
    confirm: HashMap<String, oneshot::Sender<bool>>,
    resumed: HashMap<String, oneshot::Sender<()>>,
}

#[derive(Clone)]
struct Oh {
    state: Arc<Mutex<OhState>>,
    bus: Bus,
    key: String,
}

fn ev(kind: &str, extra: Value) -> Value {
    let mut v = json!({ "kind": kind, "id": ulid::Ulid::new().to_string(), "timestamp": "2026-10-25T00:00:00Z", "source": "agent" });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    v
}

fn status(s: &str) -> Value {
    json!({ "kind": "ConversationStateUpdateEvent", "key": "execution_status", "value": s, "source": "environment" })
}

async fn oh_create(
    State(oh): State<Oh>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> (axum::http::StatusCode, Json<Value>) {
    assert_eq!(headers["x-session-api-key"], oh.key.as_str());
    let id = body["conversation_id"].as_str().unwrap().to_owned();
    let run = body["agent"]["mcp_config"]["ever"]["args"][2]
        .as_str()
        .unwrap()
        .to_owned();
    let (tx, rx) = mpsc::channel(64);
    let (confirm_tx, confirm_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    {
        let mut st = oh.state.lock().unwrap();
        st.requests.push(body.clone());
        st.events.insert(id.clone(), rx);
        st.senders.insert(id.clone(), tx.clone());
        st.confirm.insert(id.clone(), confirm_tx);
        st.resumed.insert(id.clone(), resume_tx);
    }
    // The agent asks to force-push (needs confirmation), then — told it was refused — finishes
    // through the `ever` MCP server, as the agent-server's MCP client would.
    let bus = oh.bus.clone();
    tokio::spawn(async move {
        let _ = tx.send(status("running")).await;
        let _ = tx
            .send(ev("ActionEvent", json!({ "id": "a1", "tool_name": "terminal", "tool_call": { "arguments": "{\"command\": \"git push --force origin main\"}" } })))
            .await;
        let action = tx.clone();
        let _ = action.send(status("waiting_for_confirmation")).await;
        let accepted = confirm_rx.await.unwrap_or(true);
        if accepted {
            let _ = tx
                .send(ev(
                    "ObservationEvent",
                    json!({ "action_id": "a1", "tool_name": "terminal", "observation": { "is_error": false } }),
                ))
                .await;
        } else {
            let _ = tx
                .send(ev(
                    "UserRejectObservation",
                    json!({ "action_id": "a1", "tool_name": "terminal" }),
                ))
                .await;
            let _ = tx.send(status("idle")).await;
            let _ = resume_rx.await;
            let _ = tx.send(status("running")).await;
        }
        let _ = tx
            .send(ev(
                "ActionEvent",
                json!({ "id": "a2", "tool_name": "ever_task_done", "tool_call": { "arguments": "{}" } }),
            ))
            .await;
        let out = bus
            .call(
                &run,
                "task_done",
                json!({ "outcome": "completed", "summary": "done on OpenHands" }),
            )
            .await;
        let _ = tx.send(ev("ObservationEvent", json!({ "action_id": "a2", "tool_name": "ever_task_done", "observation": { "is_error": out.is_err() } }))).await;
        let _ = tx
            .send(ev(
                "MessageEvent",
                json!({ "llm_message": { "content": [{ "type": "text", "text": "Finished." }] } }),
            ))
            .await;
        let _ = tx.send(status("finished")).await;
    });
    (axum::http::StatusCode::CREATED, Json(json!({ "id": id })))
}

/// A conversation found already waiting for confirmation (a reconnect, a resume): the socket's first
/// frame is the `full_state` snapshot, before any action this adapter saw.
async fn oh_create_waiting(
    State(oh): State<Oh>,
    Json(body): Json<Value>,
) -> (axum::http::StatusCode, Json<Value>) {
    let id = body["conversation_id"].as_str().unwrap().to_owned();
    let run = body["agent"]["mcp_config"]["ever"]["args"][2]
        .as_str()
        .unwrap()
        .to_owned();
    let (tx, rx) = mpsc::channel(64);
    let (confirm_tx, confirm_rx) = oneshot::channel();
    {
        let mut st = oh.state.lock().unwrap();
        st.requests.push(body.clone());
        st.events.insert(id.clone(), rx);
        st.confirm.insert(id.clone(), confirm_tx);
    }
    let bus = oh.bus.clone();
    tokio::spawn(async move {
        let _ = tx
            .send(
                json!({ "kind": "ConversationStateUpdateEvent", "key": "full_state",
                "value": { "execution_status": "waiting_for_confirmation" } }),
            )
            .await;
        let _ = confirm_rx.await;
        let _ = tx.send(status("running")).await;
        let _ = bus
            .call(
                &run,
                "task_done",
                json!({ "outcome": "completed", "summary": "done" }),
            )
            .await;
        let _ = tx.send(status("finished")).await;
    });
    (axum::http::StatusCode::CREATED, Json(json!({ "id": id })))
}

async fn oh_events(
    State(oh): State<Oh>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    if body["run"] == true
        && let Some(tx) = oh.state.lock().unwrap().resumed.remove(&id)
    {
        let _ = tx.send(());
    }
    Json(json!({ "success": true }))
}

async fn oh_confirm(
    State(oh): State<Oh>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut st = oh.state.lock().unwrap();
    st.confirmations.push(body.clone());
    if let Some(tx) = st.confirm.remove(&id) {
        let _ = tx.send(body["accept"] == true);
    }
    Json(json!({ "success": true }))
}

async fn oh_ws(
    State(oh): State<Oh>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    assert_eq!(headers["x-session-api-key"], oh.key.as_str());
    let rx = oh.state.lock().unwrap().events.remove(&id);
    ws.on_upgrade(move |mut socket: WebSocket| async move {
        let Some(mut rx) = rx else { return };
        while let Some(e) = rx.recv().await {
            if socket
                .send(Message::Text(e.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    })
}

/// A5-9: `OpenHands` — the conversation request (confirmation mode, the relay, `ever` over MCP),
/// a confirmation answered by the supervisor's verdict (a force push is refused), completion
/// through `ever.task_done`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openhands_asks_the_gate_and_finishes_through_ever() {
    let oh = Oh {
        state: Arc::default(),
        bus: Bus::default(),
        key: "boot-key".into(),
    };
    let router = Router::new()
        .route("/health", get(|| async { Json(json!({ "status": "ok" })) }))
        .route(
            "/ready",
            get(|| async { Json(json!({ "status": "ready" })) }),
        )
        .route(
            "/server_info",
            get(|| async { Json(json!({ "version": "1.55.1" })) }),
        )
        .route("/api/conversations", post(oh_create))
        .route("/api/conversations/{id}/events", post(oh_events))
        .route(
            "/api/conversations/{id}/events/respond_to_confirmation",
            post(oh_confirm),
        )
        .route("/sockets/events/{id}", get(oh_ws))
        .with_state(oh.clone());
    let port = serve(router).await;
    let adapter = Arc::new(OpenHandsAdapter::new(OpenHandsOptions {
        base_url: format!("http://127.0.0.1:{port}"),
        session_key: "boot-key".into(),
        relay_from_container: "10.0.2.2:8787".into(),
        agent_bin: "/usr/local/bin/ever-instance-agent".into(),
        server: None,
    }));
    let h = harness_with(|_| {}, RuntimeKind::Openhands, Some(adapter.clone())).await;
    adapter.connect(Arc::new(h.handle.clone()));
    *oh.bus.0.lock().unwrap() = Some(Arc::new(h.handle.clone()));
    h.down(assign("o1")).await;
    h.wait_state("o1", "done", 30 * MIN).await;
    let (requests, confirmations) = {
        let st = oh.state.lock().unwrap();
        (st.requests.clone(), st.confirmations.clone())
    };
    let request = &requests[0];
    assert_eq!(request["confirmation_policy"]["kind"], "AlwaysConfirm");
    assert!(
        request["agent"]["llm"]["base_url"]
            .as_str()
            .unwrap()
            .starts_with("http://10.0.2.2:8787/anthropic/r/")
    );
    assert_eq!(
        request["agent"]["llm"]["api_key"], "ever-local",
        "no credential reaches the runtime"
    );
    assert_eq!(
        request["agent"]["mcp_config"]["ever"]["args"][0],
        "mcp-serve"
    );
    assert!(
        request["initial_message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<untrusted")
    );
    assert_eq!(
        confirmations[0]["accept"], false,
        "the force push is refused"
    );
    assert!(
        confirmations[0]["reason"]
            .as_str()
            .unwrap()
            .contains("force")
    );
    let states = h.states("o1").await;
    assert_eq!(
        states.last().unwrap(),
        "working→done:completed",
        "{states:?}"
    );
}

/// A conversation already waiting for confirmation of actions this adapter never saw is refused,
/// not accepted blind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openhands_never_confirms_actions_it_did_not_see() {
    let oh = Oh {
        state: Arc::default(),
        bus: Bus::default(),
        key: "boot-key".into(),
    };
    let router = Router::new()
        .route("/health", get(|| async { Json(json!({ "status": "ok" })) }))
        .route(
            "/server_info",
            get(|| async { Json(json!({ "version": "1.55.1" })) }),
        )
        .route("/api/conversations", post(oh_create_waiting))
        .route("/api/conversations/{id}/events", post(oh_events))
        .route(
            "/api/conversations/{id}/events/respond_to_confirmation",
            post(oh_confirm),
        )
        .route("/sockets/events/{id}", get(oh_ws))
        .with_state(oh.clone());
    let port = serve(router).await;
    let adapter = Arc::new(OpenHandsAdapter::new(OpenHandsOptions {
        base_url: format!("http://127.0.0.1:{port}"),
        session_key: "boot-key".into(),
        relay_from_container: "10.0.2.2:8787".into(),
        agent_bin: "/usr/local/bin/ever-instance-agent".into(),
        server: None,
    }));
    let h = harness_with(|_| {}, RuntimeKind::Openhands, Some(adapter.clone())).await;
    adapter.connect(Arc::new(h.handle.clone()));
    *oh.bus.0.lock().unwrap() = Some(Arc::new(h.handle.clone()));
    h.down(assign("o2")).await;
    h.wait_state("o2", "done", 30 * MIN).await;
    let confirmations = oh.state.lock().unwrap().confirmations.clone();
    assert_eq!(confirmations[0]["accept"], false, "{confirmations:?}");
    assert!(
        confirmations[0]["reason"]
            .as_str()
            .unwrap()
            .contains("did not see")
    );
}

// ── OpenClaw ───────────────────────────────────────────────────────────────────────────────────

struct Runner {
    audit: String,
}

#[async_trait]
impl CommandRunner for Runner {
    async fn run(&self, argv: &[String]) -> anyhow::Result<(i32, String)> {
        let joined = argv.join(" ");
        let out = if joined.ends_with("--version") {
            "OpenClaw 2026.10.6 (8c1f2aa)\n".to_owned()
        } else if joined.contains("docker") {
            "[\"name=seccomp,profile=builtin\",\"name=rootless\"]".to_owned()
        } else if joined.contains("security audit") {
            self.audit.clone()
        } else {
            r#"{"agentId":"main","sandbox":{"mode":"all","backend":"docker","sessionIsSandboxed":true}}"#.to_owned()
        };
        Ok((0, out))
    }
}

#[derive(Clone, Default)]
struct Oc {
    bus: Bus,
    frames: Arc<Mutex<Vec<Value>>>,
    hold: Arc<Mutex<bool>>,
}

async fn oc_ws(State(oc): State<Oc>, ws: WebSocketUpgrade) -> axum::response::Response {
    ws.on_upgrade(move |mut socket: WebSocket| async move {
        let send = |v: Value| Message::Text(v.to_string().into());
        let _ = socket.send(send(json!({ "type": "event", "event": "connect.challenge", "payload": { "nonce": "n-1", "ts": 1 } }))).await;
        while let Some(Ok(Message::Text(t))) = socket.recv().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            oc.frames.lock().unwrap().push(v.clone());
            match v["method"].as_str() {
                Some("connect") => {
                    let ok = v["params"]["minProtocol"] == 4 && v["params"]["device"]["signature"].is_string();
                    let _ = socket.send(send(json!({ "type": "res", "id": v["id"], "ok": ok, "payload": { "type": "hello-ok", "protocol": 4 } }))).await;
                }
                Some("chat.send") => {
                    let run = v["params"]["idempotencyKey"].as_str().unwrap().to_owned();
                    let key = format!("agent:main:{}", v["params"]["sessionKey"].as_str().unwrap());
                    let _ = socket.send(send(json!({ "type": "res", "id": v["id"], "ok": true, "payload": { "runId": run, "status": "started" } }))).await;
                    let event = |name: &str, payload: Value| json!({ "type": "event", "event": name, "payload": payload });
                    let _ = socket.send(send(event("agent", json!({ "runId": run, "sessionKey": key, "stream": "lifecycle", "data": { "phase": "start" } })))).await;
                    let _ = socket.send(send(event("agent", json!({ "runId": run, "stream": "tool", "data": { "phase": "start", "name": "exec" } })))).await;
                    let _ = socket.send(send(event("agent", json!({ "runId": run, "stream": "tool", "data": { "phase": "result", "name": "exec" } })))).await;
                    if *oc.hold.lock().unwrap() {
                        continue;
                    }
                    // The Gateway's MCP client calls `ever` with the alias run (one Gateway).
                    let out = oc.bus.call("openclaw", "task_done", json!({ "outcome": "completed", "summary": "done on OpenClaw" })).await;
                    assert!(out.is_ok(), "{out:?}");
                    let _ = socket.send(send(event("agent", json!({ "runId": run, "stream": "lifecycle", "data": { "phase": "end" } })))).await;
                    let _ = socket.send(send(event("chat", json!({ "runId": run, "sessionKey": key, "seq": 3, "state": "final" })))).await;
                }
                Some("chat.abort") => {
                    let run = v["params"]["runId"].as_str().unwrap_or_default().to_owned();
                    let _ = socket.send(send(json!({ "type": "event", "event": "chat", "payload": { "runId": run, "state": "aborted" } }))).await;
                }
                _ => {}
            }
        }
    })
}

async fn openclaw(audit: &str, allowed: bool) -> (common::Harness, Oc) {
    let oc = Oc::default();
    let router = Router::new()
        .route("/", get(oc_ws))
        .route(
            "/healthz",
            get(|| async { Json(json!({ "ok": true, "status": "live" })) }),
        )
        .route("/readyz", get(|| async { Json(json!({ "ready": true })) }))
        .with_state(oc.clone());
    let port = serve(router).await;
    let dir = common::temp_dir("oc");
    let adapter = Arc::new(
        OpenClawAdapter::new(
            OpenClawOptions {
                binary: "openclaw".into(),
                docker: "docker".into(),
                agent_bin: "/usr/local/bin/ever-instance-agent".into(),
                config_path: dir.join("openclaw.json"),
                skills_dir: dir.join("skills"),
                workspace: dir.clone(),
                env: Vec::new(),
                external_gateway: true,
                relay: "127.0.0.1:8787".into(),
                port,
            },
            Arc::new(common::FakeLauncher::default()),
            Arc::new(Runner {
                audit: audit.to_owned(),
            }),
        )
        .unwrap(),
    );
    let h = harness_with(
        |c| c.runtime_flags.openclaw_allowed = allowed,
        RuntimeKind::Openclaw,
        Some(adapter),
    )
    .await;
    *oc.bus.0.lock().unwrap() = Some(Arc::new(h.handle.clone()));
    (h, oc)
}

const CLEAN: &str = r#"{"ts":1,"summary":{"critical":0,"warn":1,"info":2},"findings":[]}"#;
const CRITICAL: &str = r#"{"ts":1,"summary":{"critical":1,"warn":0,"info":0},"findings":[{"checkId":"sandbox.off","severity":"critical","title":"x"}]}"#;

/// A5-10: without `runtime_flags.openclaw_allowed` nothing starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_stays_off_without_the_flag() {
    let (h, oc) = openclaw(CLEAN, false).await;
    h.down(assign("c1")).await;
    tokio::time::sleep(5 * MIN).await;
    assert_eq!(h.states("c1").await, vec!["new→queued:assigned"]);
    assert!(
        oc.frames.lock().unwrap().is_empty(),
        "the Gateway was never asked"
    );
}

/// A5-10: a critical audit finding refuses the runtime (`runtime.unhealthy`), the task waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_refuses_work_when_a_probe_fails() {
    let (h, oc) = openclaw(CRITICAL, true).await;
    h.down(assign("c2")).await;
    h.wait_alert("runtime.unhealthy", 10 * MIN).await;
    h.wait_state("c2", "queued", MIN).await;
    let states = h.states("c2").await;
    assert_eq!(
        states.last().unwrap(),
        "briefing→queued:runtime_unhealthy",
        "{states:?}"
    );
    assert!(
        !oc.frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["method"] == "chat.send"),
        "no task reached the Gateway"
    );
}

/// A5-10: with the flag and clean probes a task runs as the session `task:<id>` over a signed
/// connect; a revoked flag stops a running one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_runs_with_the_flag_and_clean_probes_and_stops_when_revoked() {
    let (h, oc) = openclaw(CLEAN, true).await;
    h.down(assign("c3")).await;
    h.wait_state("c3", "done", 30 * MIN).await;
    let frames = oc.frames.lock().unwrap().clone();
    let connect = frames.iter().find(|f| f["method"] == "connect").unwrap();
    assert_eq!(connect["params"]["role"], "operator");
    assert_eq!(connect["params"]["device"]["nonce"], "n-1");
    let send = frames.iter().find(|f| f["method"] == "chat.send").unwrap();
    assert_eq!(send["params"]["sessionKey"], "task:c3");

    // A running task, then the controller revokes the flag (signed `config.update`).
    *oc.hold.lock().unwrap() = true;
    h.down(assign("c4")).await;
    h.wait_state("c4", "working", 30 * MIN).await;
    let update = ever_one_instance_proto::link::ConfigUpdate {
        config_version: 3,
        egress_allow: Value::Null,
        budget_overrides: Value::Null,
        allowed_models: None,
        toolchains: Value::Null,
        managed: true,
        gate_mode: "buyer_approves".into(),
        gate: Default::default(),
        retention_days: 30,
        runtime_flags: ever_one_instance_proto::link::RuntimeFlags {
            openclaw_allowed: false,
            attach_override: false,
        },
        signature: None,
    };
    let mut raw = serde_json::to_value(common::frame(
        ever_one_instance_proto::link::Body::ConfigUpdate(Box::new(update)),
    ))
    .unwrap();
    raw["payload"].as_object_mut().unwrap().remove("signature");
    let sig = h.sign(&raw["payload"]);
    raw["payload"]["signature"] = json!(sig);
    h.down_raw(raw).await;
    h.wait_state("c4", "waiting_operator", 30 * MIN).await;
    assert_eq!(
        h.states("c4").await.last().unwrap(),
        "working→waiting_operator:runtime_revoked"
    );
}
