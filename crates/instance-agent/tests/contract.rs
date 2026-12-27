//! The adapter contract suite (spec 016 A5-9; IA §13.2 #16): scenarios 2, 4, 7 and 10 run once per
//! adapter fixture set — `claude-code` cli and sdk, `codex`, `openhands`, `openclaw` — so every
//! adapter's event mapping is exercised in the loop. Each set's recorded stream goes through that
//! adapter's own mapper (`StreamParser`, `ExecParser`, `EventMapper`, `GatewayMapper`); the loop sees
//! exactly those events, replayed by the `scripted` adapter registered as that runtime. The
//! recording's own `ever` calls are replaced by the scenario's, which go through the supervisor's
//! tools as a harness's MCP calls do. The real processes run tasks in the container e2e
//! (`tests/runtimes.rs`), the `openhands` and `openclaw` adapters against protocol fakes
//! (`tests/adapters.rs`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "tests read as scenarios"
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Harness, assign, event, harness_release, secs, sleep, tool, wait_file};
use ever_one_instance_agent::adapters::AdapterEvent;
use ever_one_instance_agent::adapters::claude_code::StreamParser;
use ever_one_instance_agent::adapters::codex::ExecParser;
use ever_one_instance_agent::adapters::openclaw::GatewayMapper;
use ever_one_instance_agent::adapters::openhands::EventMapper;
use ever_one_instance_agent::adapters::scripted::ScriptedAdapter;
use ever_one_instance_agent::relay::RelayEvent;
use ever_one_instance_agent::supervisor::Input;
use ever_one_instance_proto::link::{ActionResult, Actor, Body, InstanceCommand, TaskMessage};
use ever_one_instance_proto::routes::{InstanceState, MeterKind, MeterReason, RuntimeKind};
use serde_json::{Value, json};

/// One scaled minute (`common::SCALE`).
const MIN: Duration = Duration::from_millis(200);

/// How long the supervisor may take to handle one event, in real time, as the harness waits.
const HANDLED_WITHIN: Duration = Duration::from_mins(1);

/// One adapter's recorded run, mapped by that adapter.
struct Set {
    runtime: RuntimeKind,
    /// The session the run reported: what a resumed run must name.
    session: &'static str,
    events: Vec<AdapterEvent>,
}

fn claude(lines: &str) -> Vec<AdapterEvent> {
    let mut parser = StreamParser::default();
    lines.lines().flat_map(|l| parser.feed(l).0).collect()
}

fn set(name: &str) -> Set {
    match name {
        "claude-code-cli" => Set {
            runtime: RuntimeKind::ClaudeCode,
            session: "5a7c0b1e-3f6d-4e2a-9b8c-1d2e3f4a5b6c",
            events: claude(include_str!("fixtures/claude-code/stream-json-2.1.jsonl")),
        },
        "claude-code-sdk" => Set {
            runtime: RuntimeKind::ClaudeCode,
            session: "4a2a6454-e153-4bcb-95c9-c0ea686a1900",
            events: claude(include_str!("fixtures/claude-code/sdk-0.3.jsonl")),
        },
        "codex" => {
            let mut parser = ExecParser::default();
            Set {
                runtime: RuntimeKind::Codex,
                session: "01a170e0-0000-7000-8000-000000000001",
                events: include_str!("fixtures/codex/exec-json-0.163.jsonl")
                    .lines()
                    .flat_map(|l| parser.feed(l))
                    .collect(),
            }
        }
        "openhands" => {
            // The adapter reports the conversation it created; the stream is that conversation's.
            let conversation = "0b3f5d4e-7c21-4a8e-9f10-2d3c4b5a6e7f";
            let mut mapper = EventMapper::default();
            let mut events = vec![AdapterEvent::Started {
                session: Some(conversation.into()),
            }];
            for line in include_str!("fixtures/openhands/events-1.55.jsonl").lines() {
                events.extend(mapper.map(&serde_json::from_str(line).unwrap()).0);
            }
            Set {
                runtime: RuntimeKind::Openhands,
                session: conversation,
                events,
            }
        }
        "openclaw" => {
            // The adapter reports the Gateway session it sends to; the frames are that run's.
            let key = "task:t1";
            let mut mapper = GatewayMapper::default();
            let mut events = vec![AdapterEvent::Started {
                session: Some(key.into()),
            }];
            for line in include_str!("fixtures/openclaw/gateway-2026.10.jsonl").lines() {
                let frame: Value = serde_json::from_str(line).unwrap();
                events.extend(
                    mapper
                        .map(frame["event"].as_str().unwrap(), &frame["payload"])
                        .0,
                );
            }
            Set {
                runtime: RuntimeKind::Openclaw,
                session: key,
                events,
            }
        }
        other => panic!("no fixture set {other}"),
    }
}

fn is_ever(e: &AdapterEvent) -> bool {
    matches!(e, AdapterEvent::ToolCall { name, .. } | AdapterEvent::ToolResult { name, .. }
        if name.starts_with("mcp__ever__") || name.starts_with("ever"))
}

/// The set's events as script steps (its `ever` calls and its exit left to the scenario);
/// `whole_turn: false` leaves the run mid-turn.
fn steps(set: &Set, whole_turn: bool) -> Vec<Value> {
    set.events
        .iter()
        .filter(|e| !is_ever(e) && !matches!(e, AdapterEvent::Exited { .. }))
        .filter(|e| whole_turn || !matches!(e, AdapterEvent::TurnEnded { .. } | AdapterEvent::Idle))
        .map(|e| event(serde_json::to_value(e).unwrap()))
        .collect()
}

fn files_changed(set: &Set) -> u32 {
    let n = set
        .events
        .iter()
        .filter(|e| matches!(e, AdapterEvent::FileChanged { .. }))
        .count();
    u32::try_from(n).unwrap()
}

/// A loop whose runtime is the set's, served by a replaying `scripted` adapter.
async fn harness_for(set: &Set, on_exhausted: Option<&str>) -> (Harness, Arc<ScriptedAdapter>) {
    let replay = Arc::new(ScriptedAdapter::new(set.runtime));
    let openclaw = set.runtime == RuntimeKind::Openclaw;
    let on_exhausted = on_exhausted.map(str::to_owned);
    let h = harness_release(
        |c| c.runtime_flags.openclaw_allowed = openclaw,
        set.runtime,
        Some(replay.clone()),
        move |r| {
            if let Some(mode) = on_exhausted {
                r.on_exhausted = Some(mode);
            }
        },
    )
    .await;
    replay.connect(Arc::new(h.handle.clone()));
    (h, replay)
}

/// #2: assign → briefing → working → `task_done` → done, the meter transitions, the heartbeats,
/// the diary (the files the stream reported).
async fn runs_to_done(name: &str) {
    let s = set(name);
    let (mut h, replay) = harness_for(&s, None).await;
    let mut script = vec![tool("get_task", json!({}))];
    script.extend(steps(&s, true));
    script.push(sleep(secs(70)));
    script.push(tool(
        "task_done",
        json!({"outcome": "completed", "summary": "done"}),
    ));
    replay.push("t1", script);
    let id = h.down(assign("t1")).await;
    h.wait_state("t1", "done", 30 * MIN).await;
    assert_eq!(
        h.states("t1").await,
        vec![
            "new→queued:assigned",
            "queued→briefing:slot_free",
            "briefing→working:brief_ready",
            "working→done:completed"
        ],
        "{name}"
    );
    assert!(h.acks().contains(&id));
    let meter = h.meter().await;
    let changes: Vec<(InstanceState, Option<MeterReason>)> = meter
        .iter()
        .filter(|e| e.kind == MeterKind::StateChange)
        .map(|e| (e.state, e.reason))
        .collect();
    assert_eq!(
        changes,
        vec![
            (InstanceState::Ready, Some(MeterReason::Recovery)),
            (InstanceState::Waiting, Some(MeterReason::TaskStarted)),
            (InstanceState::Working, Some(MeterReason::TaskStarted)),
            (InstanceState::Ready, Some(MeterReason::TaskDone)),
        ],
        "{name}"
    );
    assert!(
        meter.iter().any(|e| e.kind == MeterKind::Heartbeat),
        "{name}: a heartbeat while working"
    );
    assert!(meter.iter().all(|e| e.check().is_ok()));
    let diary = h
        .outbox()
        .await
        .into_iter()
        .filter_map(|b| match b {
            Body::DiaryUpsert(d) => Some(d),
            _ => None,
        })
        .next_back()
        .unwrap();
    assert_eq!(diary.tasks[0].state_at_end, "done", "{name}");
    assert_eq!(diary.files_touched.count, files_changed(&s), "{name}");
    assert_eq!(replay.resumes("t1"), vec![None], "{name}");
}

/// #4: `ask_client` → `waiting_client` → `task.message` → the run resumes the stream's session.
async fn asks_the_client_and_resumes(name: &str) {
    let s = set(name);
    let (h, replay) = harness_for(&s, None).await;
    let mut first = vec![tool("get_task", json!({}))];
    first.extend(steps(&s, true));
    first.push(tool("ask_client", json!({"question": "Which branch?"})));
    replay.push("t2", first);
    let mut second = steps(&s, true);
    second.push(tool(
        "task_done",
        json!({"outcome": "completed", "summary": "ok"}),
    ));
    replay.push("t2", second);
    h.down(assign("t2")).await;
    h.wait_state("t2", "waiting_client", 10 * MIN).await;
    let question = h
        .outbox()
        .await
        .into_iter()
        .find_map(|b| match b {
            Body::ActionRequest(r) if r.kind == "message.reply" => Some(r),
            _ => None,
        })
        .unwrap();
    h.down(Body::ActionResult(ActionResult {
        action_id: question.action_id.clone(),
        task_id: "t2".into(),
        status: "executed".into(),
        note: None,
        result: None,
    }))
    .await;
    h.down(Body::TaskMessage(TaskMessage {
        task_id: "t2".into(),
        thread_id: "th-1".into(),
        actor: Actor {
            kind: "client".into(),
            display: "Ana".into(),
            id: None,
        },
        text: "main, thanks".into(),
        ts: time::OffsetDateTime::now_utc(),
    }))
    .await;
    h.wait_state("t2", "done", 10 * MIN).await;
    let states = h.states("t2").await;
    assert!(
        states
            .iter()
            .any(|t| t.starts_with("working→waiting_client")),
        "{name}: {states:?}"
    );
    assert!(
        states.contains(&"waiting_client→working:resumed".to_owned()),
        "{name}: {states:?}"
    );
    assert_eq!(
        replay.resumes("t2"),
        vec![None, Some(s.session.to_owned())],
        "{name}: the second run resumes the session the stream reported"
    );
    assert!(
        h.meter()
            .await
            .iter()
            .any(|e| e.reason == Some(MeterReason::TaskResumed))
    );
}

/// #7 with `on_exhausted = pause_task`: `budget.80` informs, the gateway's `budget_exhausted` parks
/// the working task.
async fn budget_pauses_the_task(name: &str) {
    let s = set(name);
    let (h, replay) = harness_for(&s, Some("pause_task")).await;
    let mut script = vec![tool("get_task", json!({}))];
    script.extend(steps(&s, false));
    script.push(sleep(secs(600)));
    replay.push("t7", script);
    h.down(assign("t7")).await;
    h.wait_state("t7", "working", 5 * MIN).await;
    h.sender
        .send(Input::Relay(RelayEvent::Budget80 {
            used_micros: 8_000_000,
        }))
        .await
        .unwrap();
    h.sender
        .send(Input::Relay(RelayEvent::Budget100 { source: "gateway" }))
        .await
        .unwrap();
    h.wait_state("t7", "waiting_operator", 5 * MIN).await;
    assert_eq!(
        h.states("t7").await.last().unwrap(),
        "working→waiting_operator:budget_exhausted",
        "{name}"
    );
    let alerts = h.alerts().await;
    assert!(alerts.contains(&"budget.80".to_owned()) && alerts.contains(&"budget.100".to_owned()));
    assert_eq!(
        h.meter().await.last().unwrap().reason,
        Some(MeterReason::BudgetStop),
        "{name}"
    );
}

/// #7 with `on_exhausted = downgrade_class`: the relay moves to the cheap class and the task
/// carries on to done.
///
/// The run ends only once the downgrade is in force. A fixed wait (two scaled minutes, 400 ms)
/// let a busy machine end the task first; the event, queued but not yet handled, then lost the
/// race with the check.
async fn budget_downgrades_and_finishes(name: &str) {
    let s = set(name);
    let (h, replay) = harness_for(&s, Some("downgrade_class")).await;
    let downgraded = h.dir.join("downgraded-t9");
    let mut script = vec![tool("get_task", json!({}))];
    script.extend(steps(&s, false));
    script.push(wait_file(&downgraded));
    script.push(tool(
        "task_done",
        json!({"outcome": "completed", "summary": "on the cheap class"}),
    ));
    replay.push("t9", script);
    h.down(assign("t9")).await;
    h.wait_state("t9", "working", 5 * MIN).await;
    h.sender
        .send(Input::Relay(RelayEvent::Budget100 { source: "local" }))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + HANDLED_WITHIN;
    while !h.relay.downgraded() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{name}: the relay never downgraded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::write(&downgraded, b"").unwrap();
    h.wait_state("t9", "done", 10 * MIN).await;
    let states = h.states("t9").await;
    assert!(
        !states.iter().any(|t| t.contains("budget_exhausted")),
        "{name}: {states:?}"
    );
    assert!(h.alerts().await.contains(&"budget.100".to_owned()));
}

/// Pause drains a run mid-turn (acked after the drain), resume starts it again on the stream's
/// session.
async fn pause_drains_and_resume_continues(name: &str) {
    let s = set(name);
    let (mut h, replay) = harness_for(&s, None).await;
    let mut busy = vec![tool("get_task", json!({}))];
    busy.extend(steps(&s, false));
    for _ in 0..20 {
        busy.push(sleep(secs(20)));
        busy.push(event(json!({"event": "assistant_text", "chars": 1})));
    }
    replay.push("t8", busy);
    let mut after = steps(&s, true);
    after.push(tool(
        "task_done",
        json!({"outcome": "completed", "summary": "after the pause"}),
    ));
    replay.push("t8", after);
    h.down(assign("t8")).await;
    h.wait_state("t8", "working", 5 * MIN).await;
    let _ = h.acks();
    let pause = h
        .down(Body::InstanceCommand(InstanceCommand {
            command: "pause".into(),
            args: json!({}),
            issued_by: "operator:ana".into(),
            nonce: "n1".into(),
        }))
        .await;
    h.wait_ack(&pause).await;
    let meter = h.meter().await;
    assert_eq!(meter.last().unwrap().state, InstanceState::Paused, "{name}");
    assert_eq!(
        meter.last().unwrap().reason,
        Some(MeterReason::OperatorPause)
    );
    h.down(Body::InstanceCommand(InstanceCommand {
        command: "resume".into(),
        args: json!({}),
        issued_by: "operator:ana".into(),
        nonce: "n2".into(),
    }))
    .await;
    h.wait_state("t8", "done", 10 * MIN).await;
    let resumed = h
        .meter()
        .await
        .into_iter()
        .find(|e| e.reason == Some(MeterReason::TaskResumed))
        .unwrap();
    assert_eq!(resumed.state, InstanceState::Working);
    assert_eq!(
        replay.resumes("t8"),
        vec![None, Some(s.session.to_owned())],
        "{name}: the drained run resumes on its session"
    );
}

macro_rules! contract {
    ($($module:ident => $set:literal),* $(,)?) => {$(
        mod $module {
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn scenario_2_runs_to_done() {
                super::runs_to_done($set).await;
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn scenario_4_asks_the_client_and_resumes() {
                super::asks_the_client_and_resumes($set).await;
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn scenario_7_budget_pauses_the_task() {
                super::budget_pauses_the_task($set).await;
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn scenario_7_budget_downgrades_and_finishes() {
                super::budget_downgrades_and_finishes($set).await;
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn scenario_10_pause_drains_and_resume_continues() {
                super::pause_drains_and_resume_continues($set).await;
            }
        }
    )*};
}

contract! {
    claude_code_cli => "claude-code-cli",
    claude_code_sdk => "claude-code-sdk",
    codex => "codex",
    openhands => "openhands",
    openclaw => "openclaw",
}
