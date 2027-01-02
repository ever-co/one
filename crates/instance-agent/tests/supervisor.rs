//! The task loop against the `scripted` adapter (spec 016 A5-2 … A5-5; IA §13.2 scenarios 2–7, 9,
//! 10, 15, 17). The loop's timers run [`common::SCALE`] times faster: tokio's paused clock cannot
//! drive sqlx's SQLite worker threads (the meter's own unit tests use the paused clock).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::double_ended_iterator_last,
    clippy::items_after_statements,
    clippy::default_trait_access,
    reason = "tests read as scenarios"
)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::{assign, event, exit, harness, harness_with, secs, sleep, tool};
use ever_one_instance_agent::adapters::scripted::ScriptedAdapter;
use ever_one_instance_agent::adapters::{
    AdapterCapabilities, AdapterError, AdapterHealth, AttachMode, CompatStatus, EventStream,
    InstallReport, MessageDelivery, ReleaseCtx, RunHandle, RunId, RunMessage, RuntimeAdapter,
    SessionAttach, StopMode, StopOutcome, TaskSpec,
};
use ever_one_instance_agent::relay::RelayEvent;
use ever_one_instance_agent::supervisor::Input;
use ever_one_instance_proto::link::{
    ActionResult, Actor, Body, ConfigUpdate, InstanceCommand, TaskMessage, Welcome,
};
use ever_one_instance_proto::routes::{InstanceState, MeterKind, MeterReason, RuntimeKind};
use serde_json::json;

/// One scaled minute (`common::SCALE`).
const MIN: Duration = Duration::from_millis(200);

fn action_requests(bodies: &[Body]) -> Vec<ever_one_instance_proto::link::ActionRequest> {
    bodies
        .iter()
        .filter_map(|b| match b {
            Body::ActionRequest(r) => Some((**r).clone()),
            _ => None,
        })
        .collect()
}

/// A5-2: assign → briefing → working → `task_done` → done, with the meter transitions and the
/// heartbeats of an active run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_runs_to_done_with_meter_transitions_and_heartbeats() {
    let mut h = harness(|_| {}).await;
    let text = || event(json!({"event": "assistant_text", "chars": 10}));
    h.scripted.push(
        "t1",
        vec![
            tool("get_task", json!({})),
            sleep(secs(50)),
            text(),
            sleep(secs(50)),
            text(),
            sleep(secs(50)),
            tool("report_progress", json!({"text": "halfway"})),
            tool("request_action", json!({"kind": "pr.draft", "target": {"repo": "acme/web"}, "reason": "open the draft"})),
            tool("task_done", json!({"outcome": "completed", "summary": "done"})),
        ],
    );
    let id = h.down(assign("t1")).await;
    h.wait_state("t1", "done", 30 * MIN).await;
    assert_eq!(
        h.states("t1").await,
        vec![
            "new→queued:assigned",
            "queued→briefing:slot_free",
            "briefing→working:brief_ready",
            "working→done:completed"
        ]
    );
    assert!(h.acks().contains(&id), "the assignment is acked");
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
        ]
    );
    let beats: Vec<u64> = meter
        .iter()
        .filter(|e| e.kind == MeterKind::Heartbeat)
        .map(|e| e.mono_ms)
        .collect();
    assert!(beats.len() >= 2, "heartbeats while active: {beats:?}");
    assert!(
        beats.windows(2).all(|w| w[1] - w[0] >= 190),
        "a heartbeat per scaled minute at most: {beats:?}"
    );
    let seqs: Vec<u64> = meter.iter().map(|e| e.seq).collect();
    assert_eq!(
        seqs,
        (1..=seqs.len() as u64).collect::<Vec<_>>(),
        "seq from 1, no gaps"
    );
    assert!(
        meter
            .iter()
            .all(|e| e.boot_id == "boot-1" && e.check().is_ok())
    );
    let bodies = h.outbox().await;
    assert!(
        bodies
            .iter()
            .any(|b| matches!(b, Body::InstanceReady(r) if r.smoke == "skipped"))
    );
    let actions = action_requests(&bodies);
    assert!(
        actions.iter().any(|a| a.kind == "pr.draft"
            && a.mode == "execute"
            && a.policy_class == "auto_approved")
    );
    assert!(
        actions
            .iter()
            .any(|a| a.kind == "message.progress" && a.mode == "execute")
    );
    let diary = bodies
        .iter()
        .filter_map(|b| match b {
            Body::DiaryUpsert(d) => Some(d.clone()),
            _ => None,
        })
        .last()
        .unwrap();
    assert_eq!(diary.tasks[0].state_at_end, "done");
    assert!(diary.operator_notes.is_empty());
    assert_eq!(
        h.task_state("t1").await,
        None,
        "a finished task is forgotten"
    );
}

/// IA §13.2 #4: `ask_client` → `waiting_client` → `task.message` → resume → done; `get_task` wraps
/// the client's text.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_client_waits_for_the_answer_and_resumes() {
    let h = harness(|_| {}).await;
    h.scripted.push(
        "t2",
        vec![tool("ask_client", json!({"question": "Which branch?"}))],
    );
    h.scripted.push(
        "t2",
        vec![tool(
            "task_done",
            json!({"outcome": "completed", "summary": "ok"}),
        )],
    );
    h.down(assign("t2")).await;
    h.wait_state("t2", "waiting_client", 10 * MIN).await;
    let bodies = h.outbox().await;
    assert!(
        bodies.iter().any(
            |b| matches!(b, Body::Question(q) if q.to == "client" && q.text == "Which branch?")
        )
    );
    let meter = h.meter().await;
    assert_eq!(meter.last().unwrap().reason, Some(MeterReason::ClientReply));
    assert_eq!(meter.last().unwrap().state, InstanceState::Waiting);
    // The question went out through the gate (`message.reply`): Ever Ops reports it executed.
    let reply = action_requests(&bodies)
        .into_iter()
        .find(|a| a.kind == "message.reply")
        .unwrap();
    assert_eq!(
        (reply.mode.as_str(), reply.approver.as_deref()),
        ("approve", Some("operator"))
    );
    h.down(Body::ActionResult(ActionResult {
        action_id: reply.action_id,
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
        states.contains(&"waiting_client→working:resumed".to_owned()),
        "{states:?}"
    );
    let resumed = h
        .meter()
        .await
        .into_iter()
        .find(|e| e.reason == Some(MeterReason::TaskResumed));
    assert!(resumed.is_some(), "a resumed working period");
}

/// IA §13.2 #3: executed, queued (approve, operator), refused; `action.result` approve and reject →
/// `review` → `done` / `working`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approvals_move_review_to_done_or_back_to_working() {
    let h = harness(|_| {}).await;
    let ready = || {
        tool(
            "request_action",
            json!({"kind": "pr.ready", "target": {"repo": "acme/web", "pr_number": 7}, "reason": "ready for review"}),
        )
    };
    let done = || {
        tool(
            "task_done",
            json!({"outcome": "completed", "summary": "PR ready"}),
        )
    };
    h.scripted.push(
        "t3",
        vec![
            tool(
                "request_action",
                json!({"kind": "pr.merge", "target": {"repo": "acme/web"}, "reason": "merge it"}),
            ),
            ready(),
            done(),
        ],
    );
    h.down(assign("t3")).await;
    h.wait_state("t3", "review", 10 * MIN).await;
    let bodies = h.outbox().await;
    let actions = action_requests(&bodies);
    let pr_ready = actions.iter().find(|a| a.kind == "pr.ready").unwrap();
    assert_eq!(
        (pr_ready.mode.as_str(), pr_ready.approver.as_deref()),
        ("approve", Some("operator"))
    );
    assert!(
        actions.iter().all(|a| a.kind != "pr.merge"),
        "a forbidden kind never leaves"
    );
    assert!(
        h.alerts()
            .await
            .contains(&"policy.forbidden_attempt".to_owned())
    );
    assert_eq!(
        h.meter().await.last().unwrap().reason,
        Some(MeterReason::ApprovalPending)
    );
    h.down(Body::ActionResult(ActionResult {
        action_id: pr_ready.action_id.clone(),
        task_id: "t3".into(),
        status: "approved".into(),
        note: None,
        result: None,
    }))
    .await;
    h.wait_state("t3", "done", 5 * MIN).await;
    assert_eq!(h.states("t3").await.last().unwrap(), "review→done:approved");

    // Rejected: back to working with the feedback, then done.
    h.scripted.push("t4", vec![ready(), done()]);
    h.scripted.push("t4", vec![done()]);
    h.down(assign("t4")).await;
    h.wait_state("t4", "review", 10 * MIN).await;
    let action = action_requests(&h.outbox().await)
        .into_iter()
        .rfind(|a| a.task_id == "t4")
        .unwrap();
    h.down(Body::ActionResult(ActionResult {
        action_id: action.action_id,
        task_id: "t4".into(),
        status: "rejected".into(),
        note: Some("add a test".into()),
        result: None,
    }))
    .await;
    h.wait_state("t4", "done", 10 * MIN).await;
    let states = h.states("t4").await;
    assert!(
        states.contains(&"review→working:resumed".to_owned()),
        "{states:?}"
    );
}

/// IA §13.2 #5: an idle stall is back-dated, never below the last heartbeat, and no idle window
/// is billed; `task.stalled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_stall_is_back_dated_to_the_last_heartbeat() {
    let h = harness(|_| {}).await;
    // The run's only activity is its start (the adapter's `Started`, then `TurnStarted`, which
    // moves the task to working); then it sleeps past the idle timeout. No tool call: a call in
    // flight keeps windows active, and how many a call spans depends on the machine's load.
    h.scripted.push("t5", vec![sleep(secs(1200))]);
    h.down(assign("t5")).await;
    h.wait_state("t5", "waiting_operator", 30 * MIN).await;
    assert_eq!(
        h.states("t5").await.last().unwrap(),
        "working→waiting_operator:stalled"
    );
    h.wait_alert("task.stalled", 30 * MIN).await;
    let meter = h.meter().await;
    let start = meter
        .iter()
        .find(|e| e.state == InstanceState::Working)
        .unwrap()
        .mono_ms;
    let stall = meter
        .iter()
        .rfind(|e| e.kind == MeterKind::StateChange)
        .unwrap();
    assert_eq!(stall.state, InstanceState::Waiting);
    // From the recorded events, not the wall clock: a loaded runner ran a tick 127 ms late, and a
    // bound in milliseconds billed that lateness to the rule.
    //
    // The last activity is the `TurnStarted` handled in the same step as the move to working. A
    // tick bills a window only while the meter is `Working`, and only when the activity is not older
    // than the window's start (both read on the supervisor's clock, one step after the other). The
    // adapter's `Started` refreshes the activity too and may fall in an earlier window, but the task
    // is still `briefing` then, which the meter counts as `Waiting`: a tick there moves the window's
    // start on and bills nothing. So only the window the move to working falls in is billed, and
    // exactly one heartbeat, however late the ticks ran. A heartbeat in any idle window, before the
    // stall is seen, fails the count.
    let beats: Vec<u64> = meter
        .iter()
        .filter(|e| e.kind == MeterKind::Heartbeat)
        .map(|e| e.mono_ms)
        .collect();
    assert_eq!(
        beats.len(),
        1,
        "one heartbeat, of the window that held the run's start; no idle window is billed: \
         {beats:?} (the start at {start})"
    );
    assert!(beats[0] >= start, "the heartbeat is of this run");
    // Back-dated to the last activity, which came before that heartbeat, so the stall is dated at
    // the heartbeat: the number the meter stored as its last heartbeat when it recorded that
    // heartbeat's event (`Meter::heartbeat`), not a second reading of the clock.
    assert_eq!(
        stall.mono_ms,
        beats[0],
        "the stall is dated at the last heartbeat, never below it ({} ms after the start)",
        stall.mono_ms.saturating_sub(start)
    );
}

/// IA §13.2 #6: the same failure three times → `loop_detected`; retries back off 30 s, then 120 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_failure_three_times_is_a_loop() {
    let h = harness(|_| {}).await;
    let crash = || {
        vec![
            event(
                json!({"event": "error", "kind": "api", "retryable": true, "fingerprint": 42, "message": "upstream 500"}),
            ),
            exit(1),
        ]
    };
    for _ in 0..4 {
        h.scripted.push("t6", crash());
    }
    h.down(assign("t6")).await;
    h.wait_state("t6", "waiting_operator", 30 * MIN).await;
    assert_eq!(
        h.states("t6").await.last().unwrap(),
        "working→waiting_operator:loop_detected"
    );
    h.wait_alert("task.loop_detected", 30 * MIN).await;
    let alerts = h.alerts().await;
    assert_eq!(alerts.iter().filter(|a| *a == "runtime.crash").count(), 3);
}

/// IA §13.2 #7: `budget.80` informs; `budget.100` with `pause_task` parks the working task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn budget_exhaustion_pauses_the_working_task() {
    let h = harness(|_| {}).await;
    h.scripted
        .push("t7", vec![tool("get_task", json!({})), sleep(secs(600))]);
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
        "working→waiting_operator:budget_exhausted"
    );
    let alerts = h.alerts().await;
    assert!(alerts.contains(&"budget.80".to_owned()) && alerts.contains(&"budget.100".to_owned()));
    assert_eq!(
        h.meter().await.last().unwrap().reason,
        Some(MeterReason::BudgetStop)
    );
}

/// IA §13.2 #10: pause drains a run mid-turn (the pause event first, the ack after the drain); resume
/// starts it again with resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_drains_mid_turn_and_resume_continues() {
    let mut h = harness(|_| {}).await;
    let busy: Vec<serde_json::Value> = (0..20)
        .flat_map(|_| {
            [
                sleep(secs(20)),
                event(json!({"event": "assistant_text", "chars": 1})),
            ]
        })
        .collect();
    h.scripted.push("t8", busy);
    h.scripted.push(
        "t8",
        vec![tool(
            "task_done",
            json!({"outcome": "completed", "summary": "after the pause"}),
        )],
    );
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
    assert_eq!(meter.last().unwrap().state, InstanceState::Paused);
    assert_eq!(
        meter.last().unwrap().reason,
        Some(MeterReason::OperatorPause)
    );
    let status = h.handle.status().await;
    assert_eq!(status["paused"], true);
    h.down(Body::InstanceCommand(InstanceCommand {
        command: "resume".into(),
        args: json!({}),
        issued_by: "operator:ana".into(),
        nonce: "n2".into(),
    }))
    .await;
    h.wait_state("t8", "done", 10 * MIN).await;
    let meter = h.meter().await;
    let resumed = meter
        .iter()
        .find(|e| e.reason == Some(MeterReason::TaskResumed))
        .unwrap();
    assert_eq!(resumed.state, InstanceState::Working);
}

/// A5-5: offline 30 minutes → `link_lost`; no new task starts offline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_for_thirty_minutes_parks_running_tasks_and_blocks_intake() {
    let h = harness(|_| {}).await;
    let busy: Vec<serde_json::Value> = (0..400)
        .flat_map(|_| {
            [
                sleep(secs(20)),
                event(json!({"event": "assistant_text", "chars": 1})),
            ]
        })
        .collect();
    h.scripted.push("t9", busy);
    h.down(assign("t9")).await;
    h.wait_state("t9", "working", 5 * MIN).await;
    h.link.status.connected.store(false, Ordering::SeqCst);
    h.down(assign("t10")).await;
    h.wait_state("t9", "waiting_operator", 45 * MIN).await;
    assert_eq!(
        h.states("t9").await.last().unwrap(),
        "working→waiting_operator:link_lost"
    );
    assert_eq!(
        h.states("t10").await,
        vec!["new→queued:assigned"],
        "nothing starts offline"
    );
}

/// A5-5 / IA §13.2 #9: a clock 90 s off starts no working period until it is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_skewed_clock_holds_intake_until_it_resyncs() {
    let h = harness(|_| {}).await;
    h.link
        .status
        .clock_offset_ms
        .store(90_000, Ordering::SeqCst);
    let now = time::OffsetDateTime::now_utc();
    h.sender
        .send(Input::Link(
            ever_one_instance_agent::link::LinkEvent::Connected(Welcome {
                server_ts: now,
                t1: now,
                resume_down_from: None,
                ack_up_to_seq: 0,
                config_version: 0,
                pending_commands: 0,
                instance_proto_version: "1.1.0".into(),
            }),
        ))
        .await
        .unwrap();
    h.scripted.push(
        "t11",
        vec![tool(
            "task_done",
            json!({"outcome": "completed", "summary": "x"}),
        )],
    );
    h.down(assign("t11")).await;
    h.wait_state("t11", "queued", 5 * MIN).await;
    h.wait_alert("clock.skew", 5 * MIN).await;
    tokio::time::sleep(2 * MIN).await;
    assert_eq!(h.states("t11").await, vec!["new→queued:assigned"]);
    h.link.status.clock_offset_ms.store(10, Ordering::SeqCst);
    h.wait_state("t11", "done", 5 * MIN).await;
}

/// A5-3 / IA §13.2 #17: an unsigned `config.update` is refused; a signed one changes the gate for the
/// next task only; trusted kinds may never hold a merge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_updates_are_verified_and_apply_at_the_next_task() {
    let h = harness(|_| {}).await;
    let update = |managed: bool, gate_mode: &str, trusted: Vec<&str>, waiver: &str| ConfigUpdate {
        config_version: 2,
        egress_allow: json!(null),
        budget_overrides: json!(null),
        allowed_models: None,
        toolchains: json!(null),
        managed,
        gate_mode: gate_mode.into(),
        gate: ever_one_instance_proto::enroll::GateSettings {
            trusted_action_kinds: trusted.into_iter().map(str::to_owned).collect(),
            waiver_ref: waiver.into(),
            ..Default::default()
        },
        retention_days: 30,
        runtime_flags: Default::default(),
        signature: None,
    };
    // Unsigned: refused whole.
    h.down(Body::ConfigUpdate(Box::new(update(
        false,
        "no_gate",
        vec![],
        "w-1",
    ))))
    .await;
    h.wait_alert("policy.config_invalid", 5 * MIN).await;

    // A task already working keeps its gate (operated: the operator approves).
    h.scripted.push(
        "t12",
        vec![
            sleep(secs(30)),
            tool(
                "request_action",
                json!({"kind": "pr.ready", "target": {"repo": "acme/web"}, "reason": "r"}),
            ),
            tool(
                "task_done",
                json!({"outcome": "needs_review", "summary": "x"}),
            ),
        ],
    );
    h.down(assign("t12")).await;
    h.wait_state("t12", "working", 5 * MIN).await;
    // Signed: automated, provider_decides with a waiver; `pr.merge` in the trusted kinds is ignored.
    let mut raw = serde_json::to_value(common::frame(Body::ConfigUpdate(Box::new(update(
        false,
        "provider_decides",
        vec!["pr.ready", "pr.merge"],
        "waiver-7",
    )))))
    .unwrap();
    raw["payload"].as_object_mut().unwrap().remove("signature");
    let sig = h.sign(&raw["payload"]);
    raw["payload"]["signature"] = json!(sig);
    let before = h.alerts().await.len();
    h.down_raw(raw).await;
    h.wait_state("t12", "review", 5 * MIN).await;
    let alerts = h.alerts().await;
    assert_eq!(
        alerts[before..],
        ["policy.config_invalid".to_owned()],
        "only the merge entry is flagged"
    );
    let first = action_requests(&h.outbox().await)
        .into_iter()
        .find(|a| a.task_id == "t12")
        .unwrap();
    assert_eq!(
        (
            first.mode.as_str(),
            first.approver.as_deref(),
            first.managed
        ),
        ("approve", Some("operator"), true)
    );

    // The next task gets the new gate: a trusted kind executes with the waiver.
    h.scripted.push(
        "t13",
        vec![
            tool(
                "request_action",
                json!({"kind": "pr.ready", "target": {"repo": "acme/web"}, "reason": "r"}),
            ),
            tool(
                "request_action",
                json!({"kind": "message.reply", "target": {}, "reason": "r"}),
            ),
            tool("task_done", json!({"outcome": "completed", "summary": "x"})),
        ],
    );
    h.down(assign("t13")).await;
    h.wait_state("t13", "review", 5 * MIN).await;
    let actions: Vec<_> = action_requests(&h.outbox().await)
        .into_iter()
        .filter(|a| a.task_id == "t13")
        .collect();
    let trusted = actions.iter().find(|a| a.kind == "pr.ready").unwrap();
    assert_eq!(trusted.mode, "execute");
    assert_eq!(
        trusted.auto_decision.as_deref(),
        Some("trusted_action_kind")
    );
    assert_eq!(trusted.waiver_ref.as_deref(), Some("waiver-7"));
    assert!(!trusted.managed);
    let gated = actions.iter().find(|a| a.kind == "message.reply").unwrap();
    assert_eq!(
        (gated.mode.as_str(), gated.approver.as_deref()),
        ("approve", Some("buyer"))
    );
}

/// Down frames are idempotent by id; tools answer honestly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_frames_are_ignored_and_memory_write_names_its_epic() {
    let mut h = harness(|_| {}).await;
    h.scripted.push("t14", vec![sleep(secs(300))]);
    let f = common::frame(assign("t14"));
    for _ in 0..2 {
        let raw = serde_json::to_value(&f).unwrap();
        h.sender
            .send(Input::Link(ever_one_instance_agent::link::LinkEvent::Down(
                Box::new(f.clone()),
                Box::new(raw),
            )))
            .await
            .unwrap();
    }
    h.wait_state("t14", "working", 5 * MIN).await;
    assert_eq!(
        h.states("t14")
            .await
            .iter()
            .filter(|s| s.ends_with(":assigned"))
            .count(),
        1
    );
    assert_eq!(
        h.acks().iter().filter(|a| **a == f.id).count(),
        2,
        "a duplicate is acked again"
    );
    let status = h.handle.status().await;
    let run = status["tasks"][0]["run_id"].as_str().unwrap().to_owned();
    use ever_one_instance_agent::adapters::ToolBus as _;
    let err = h
        .handle
        .call(&run, "memory_write", json!({}))
        .await
        .unwrap_err();
    assert!(err.contains("runtime's v1"), "{err}");
    let brief = h.handle.call(&run, "get_task", json!({})).await.unwrap();
    let body = brief["task"]["body"].as_str().unwrap();
    assert!(body.starts_with("<untrusted source=\"linear\">"), "{body}");
    assert_eq!(
        body.matches("</untrusted>").count(),
        1,
        "the client's closing tag is neutralised"
    );
    assert!(
        h.handle
            .call("nope", "get_task", json!({}))
            .await
            .unwrap_err()
            .contains("run_unknown")
    );
}

/// An approval that arrives while the run still winds down after `task_done` moves the task out of
/// `review` (otherwise it would go to the dying run and vanish).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_during_the_wind_down_is_not_lost() {
    let h = harness(|_| {}).await;
    h.scripted.push(
        "t15",
        vec![
            tool(
                "request_action",
                json!({"kind": "pr.ready", "target": {"repo": "acme/web"}, "reason": "r"}),
            ),
            tool("task_done", json!({"outcome": "completed", "summary": "x"})),
            sleep(secs(60)),
        ],
    );
    h.down(assign("t15")).await;
    h.wait_state("t15", "review", 5 * MIN).await;
    let action = action_requests(&h.outbox().await)
        .into_iter()
        .find(|a| a.task_id == "t15")
        .unwrap();
    h.down(Body::ActionResult(ActionResult {
        action_id: action.action_id,
        task_id: "t15".into(),
        status: "approved".into(),
        note: None,
        result: None,
    }))
    .await;
    h.wait_state("t15", "done", 5 * MIN).await;
    assert_eq!(
        h.states("t15").await.last().unwrap(),
        "review→done:approved"
    );
}

/// A runtime that refuses work while the machine lacks something it needs.
#[derive(Default)]
struct Refusing {
    works: AtomicBool,
    starts: AtomicUsize,
    checks: AtomicUsize,
    /// The first health check answers "healthy" only once this is notified.
    first_check: tokio::sync::Notify,
}

#[async_trait]
impl RuntimeAdapter for Refusing {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Codex
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        static SCRIPTED: std::sync::LazyLock<ScriptedAdapter> =
            std::sync::LazyLock::new(|| ScriptedAdapter::new(RuntimeKind::Codex));
        SCRIPTED.capabilities()
    }

    async fn install(&self, _: &ReleaseCtx) -> Result<InstallReport, AdapterError> {
        Ok(InstallReport::default())
    }

    async fn start_task(&self, _: TaskSpec) -> Result<RunHandle, AdapterError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Err(if self.works.load(Ordering::SeqCst) {
            AdapterError::Spawn("this test runs nothing".into())
        } else {
            AdapterError::Refused("the machine lacks something".into())
        })
    }

    async fn send_message(
        &self,
        run: &RunId,
        _: RunMessage,
    ) -> Result<MessageDelivery, AdapterError> {
        Err(AdapterError::UnknownRun(run.clone()))
    }

    fn stream_events(&self, run: &RunId) -> Result<EventStream, AdapterError> {
        Err(AdapterError::UnknownRun(run.clone()))
    }

    async fn attach_session(
        &self,
        run: &RunId,
        _: AttachMode,
    ) -> Result<SessionAttach, AdapterError> {
        Err(AdapterError::UnknownRun(run.clone()))
    }

    async fn stop(&self, run: &RunId, _: StopMode) -> Result<StopOutcome, AdapterError> {
        Err(AdapterError::UnknownRun(run.clone()))
    }

    async fn health(&self) -> AdapterHealth {
        let ok = if self.checks.fetch_add(1, Ordering::SeqCst) == 0 {
            self.first_check.notified().await;
            true
        } else {
            self.works.load(Ordering::SeqCst)
        };
        AdapterHealth {
            ok,
            version: "1".into(),
            compat: CompatStatus::Supported,
            detail: Vec::new(),
        }
    }
}

/// A refused task does not come back to the same machine in a circle: the machine takes none until
/// its check passes. The answer of a check that began before the refusal does not count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_machine_that_refused_a_task_takes_none_until_its_check_passes() {
    async fn at_least(count: &AtomicUsize, n: usize, what: &str) {
        for _ in 0..600 {
            if count.load(Ordering::SeqCst) >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{what}: {} of {n}", count.load(Ordering::SeqCst));
    }
    let runtime = Arc::new(Refusing::default());
    let h = harness_with(|_| {}, RuntimeKind::Codex, Some(runtime.clone())).await;
    at_least(&runtime.checks, 1, "a check is under way").await;
    h.down(assign("t1")).await;
    h.wait_alert("runtime.unhealthy", 60 * MIN).await;
    h.wait_state("t1", "queued", 60 * MIN).await;
    assert_eq!(runtime.starts.load(Ordering::SeqCst), 1);

    // The old check says "healthy", then new ones say the truth.
    runtime.first_check.notify_one();
    at_least(&runtime.checks, 5, "checks after the refusal").await;
    assert_eq!(runtime.starts.load(Ordering::SeqCst), 1, "tried again");
    assert_eq!(h.alerts().await, ["runtime.unhealthy"], "told once");

    runtime.works.store(true, Ordering::SeqCst);
    at_least(&runtime.starts, 2, "the task starts once the check passes").await;
}

fn command_results(bodies: &[Body]) -> Vec<ever_one_instance_proto::link::CommandResult> {
    bodies
        .iter()
        .filter_map(|b| match b {
            Body::CommandResult(r) => Some(r.clone()),
            _ => None,
        })
        .collect()
}

/// Waits for the answer to `nonce`.
async fn command_result(
    h: &common::Harness,
    nonce: &str,
) -> ever_one_instance_proto::link::CommandResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let results = command_results(&h.outbox().await);
        if let Some(r) = results.iter().find(|r| r.nonce == nonce) {
            return r.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no answer to {nonce}: {results:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn error_code(r: &ever_one_instance_proto::link::CommandResult) -> Option<&str> {
    assert_eq!(r.ok, r.error.is_none());
    r.error.as_ref().map(|e| e.code.as_str())
}

fn workspace_command(command: &str, args: serde_json::Value, nonce: &str) -> Body {
    Body::InstanceCommand(InstanceCommand {
        command: command.into(),
        args,
        issued_by: "system:test".into(),
        nonce: nonce.into(),
    })
}

/// A store that answers nothing until it is told to, then `200` to anything.
async fn held_store() -> (String, tokio::sync::watch::Sender<bool>) {
    let (open, opened) = tokio::sync::watch::channel(false);
    let answer = move || {
        let mut opened = opened.clone();
        async move {
            let _ = opened.wait_for(|open| *open).await;
            axum::http::StatusCode::OK
        }
    };
    let app = axum::Router::new()
        .fallback(axum::routing::any(answer))
        .layer(axum::extract::DefaultBodyLimit::disable());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, open)
}

/// The state database of a process that stopped while `command` (answering to `n-old`) ran.
async fn stopped_while(command: &str) -> std::path::PathBuf {
    use ever_one_instance_agent::store::Store;
    let db = common::temp_dir("seed").join("state.sqlite");
    let store = Store::open(&db).await.unwrap();
    let mut tx = store.begin().await.unwrap();
    let flight = json!({ "nonce": "n-old", "command": command }).to_string();
    Store::set_kv(&mut tx, "workspace_command", &flight)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    db
}

/// Spec 019 decisions 19–20 at the loop: every workspace command answers a durable
/// `command.result` — `bad_args`, `no_recipient` before the secrets edge was read, `busy` while
/// another runs, the export's manifest once it is done — and a frame delivered twice runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_commands_answer_command_results() {
    use ever_one_instance_agent::secrets::SecretsEvent;

    let h = harness(|_| {}).await;
    // The store holds the first part back, so a second command finds the export running.
    let (base, open) = held_store().await;
    let workspace = h.dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("README.md"), "hello").unwrap();
    let pair = ever_one_workspace_export::generate();
    let export = json!({
        "export_id": "exp_1",
        "upload": {
            "urls": [format!("{base}/part/1?X-Amz-Signature=5ecre7"), format!("{base}/part/2")],
            "part_size": 5 * 1024 * 1024,
            "expires_at": "2099-01-01T00:00:00Z"
        },
        "recipient": pair.recipient,
    });
    // Each of these holds a presigned URL where something else belongs: an answer never repeats it.
    let mut listed = export.clone();
    listed["upload"]["urls"] = export["upload"]["urls"][0].clone();
    let mut sized = export.clone();
    sized["upload"]["part_size"] = export["upload"]["urls"][0].clone();
    for (args, nonce) in [
        (json!({"export_id": 1}), "n-bad"),
        (listed, "n-bad-urls"),
        (sized, "n-bad-size"),
    ] {
        h.down(workspace_command("export_workspace", args, nonce))
            .await;
        assert_eq!(
            error_code(&command_result(&h, nonce).await),
            Some("bad_args")
        );
    }
    let phase = json!({"restore_id": "r1", "phase": format!("{base}?X-Amz-Signature=5ecre7")});
    h.down(workspace_command("restore_workspace", phase, "n-bad-phase"))
        .await;
    assert_eq!(
        error_code(&command_result(&h, "n-bad-phase").await),
        Some("bad_args")
    );
    h.down(workspace_command(
        "export_workspace",
        export.clone(),
        "n-norec",
    ))
    .await;
    assert_eq!(
        error_code(&command_result(&h, "n-norec").await),
        Some("no_recipient")
    );

    h.sender
        .send(Input::Secrets(SecretsEvent::ArchiveRecipient(Some(
            pair.recipient.clone(),
        ))))
        .await
        .unwrap();
    // The link delivers a frame again when its ack was lost.
    let frame = common::frame(workspace_command(
        "export_workspace",
        export.clone(),
        "n-exp",
    ));
    let raw = serde_json::to_value(&frame).unwrap();
    h.down_raw(raw.clone()).await;
    h.down_raw(raw.clone()).await;
    // A second export is refused while one runs; a restore key is prepared meanwhile.
    h.down(workspace_command(
        "export_workspace",
        export.clone(),
        "n-busy",
    ))
    .await;
    h.down(workspace_command(
        "restore_workspace",
        json!({"restore_id": "r1", "phase": "prepare"}),
        "n-prep",
    ))
    .await;
    assert_eq!(
        error_code(&command_result(&h, "n-busy").await),
        Some("busy")
    );
    let prepared = command_result(&h, "n-prep").await;
    assert!(
        prepared.result.as_ref().unwrap()["recipient"]
            .as_str()
            .unwrap()
            .starts_with("age1"),
        "{prepared:?}"
    );
    assert_eq!(
        h.handle.status().await["workspace_busy"],
        "export_workspace",
        "still running"
    );
    open.send(true).unwrap();
    let done = command_result(&h, "n-exp").await;
    assert!(done.ok, "{done:?}");
    let answer: ever_one_instance_proto::link::ExportWorkspaceResult =
        serde_json::from_value(done.result.clone().unwrap()).unwrap();
    assert_eq!((answer.export_id.as_str(), answer.parts), ("exp_1", 1));
    assert!(answer.manifest.file_count >= 1);
    assert_eq!(
        h.store.kv("workspace_command").await.unwrap().as_deref(),
        Some(""),
        "nothing left in flight"
    );
    h.down_raw(raw).await;

    // A restore into an instance with an active task is refused.
    h.scripted.push(
        "w1",
        vec![
            tool("get_task", json!({})),
            sleep(secs(600)),
            tool("task_done", json!({"outcome": "completed", "summary": "x"})),
        ],
    );
    h.down(assign("w1")).await;
    h.wait_state("w1", "working", 5 * MIN).await;
    h.down(workspace_command(
        "restore_workspace",
        json!({"restore_id": "r1", "phase": "fetch", "url": format!("{base}/copy"),
               "manifest": answer.manifest}),
        "n-fetch-busy",
    ))
    .await;
    assert_eq!(
        error_code(&command_result(&h, "n-fetch-busy").await),
        Some("busy")
    );
    let status = h.handle.status().await;
    assert_eq!(status["archive_recipient"], true);
    assert_eq!(status["workspace_busy"], serde_json::Value::Null);
    let bodies = h.outbox().await;
    let results = command_results(&bodies);
    assert_eq!(
        results.iter().filter(|r| r.nonce == "n-exp").count(),
        1,
        "the frame that came again did not run again"
    );
    let text = serde_json::to_string(&bodies).unwrap();
    assert!(
        !text.contains("X-Amz") && !text.contains("5ecre7"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&h.dir);
}

/// A restore holds intake until it ended: a task assigned meanwhile waits, then runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_waits_for_a_running_restore() {
    let h = harness(|_| {}).await;
    let (base, open) = held_store().await;
    h.down(workspace_command(
        "restore_workspace",
        json!({"restore_id": "r1", "phase": "prepare"}),
        "n-prep",
    ))
    .await;
    assert!(command_result(&h, "n-prep").await.ok);
    h.down(workspace_command(
        "restore_workspace",
        json!({"restore_id": "r1", "phase": "fetch", "url": format!("{base}/copy"),
               "manifest": {"file_count": 1, "bytes": 1, "sha256_tar": "0".repeat(64),
                            "sha256_ciphertext": "0".repeat(64)}}),
        "n-fetch",
    ))
    .await;
    h.scripted.push(
        "w1",
        vec![
            tool("get_task", json!({})),
            sleep(secs(600)),
            tool("task_done", json!({"outcome": "completed", "summary": "x"})),
        ],
    );
    h.down(assign("w1")).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let status = h.handle.status().await;
    assert_eq!(status["workspace_busy"], "restore_workspace");
    assert!(
        !h.states("w1").await.iter().any(|s| s.contains("→working")),
        "{:?}",
        h.states("w1").await
    );
    // The store answers with nothing at all: no copy.
    open.send(true).unwrap();
    let refused = command_result(&h, "n-fetch").await;
    assert_eq!(error_code(&refused), Some("decrypt"), "{refused:?}");
    h.wait_state("w1", "working", 60 * MIN).await;
    assert_eq!(
        h.store.kv("workspace_cleanup").await.unwrap().as_deref(),
        Some("")
    );
    let _ = std::fs::remove_dir_all(&h.dir);
}

/// A restart answers the command the last process left running `interrupted`, once, and removes the
/// plaintext a cut-off restore left in its staging directories.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_answers_the_cut_off_command_and_cleans_up() {
    let db = stopped_while("export_workspace").await;
    let h = harness(|c| c.paths.state_db = db.clone()).await;
    let first = command_results(&h.outbox().await);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].nonce, "n-old");
    assert_eq!(error_code(&first[0]), Some("interrupted"));

    let db = stopped_while("restore_workspace").await;
    let disk = common::temp_dir("cut-off");
    let workspace = disk.join("workspace");
    let stage = workspace.join(".restore-0123456789abcdef");
    std::fs::create_dir_all(stage.join("acme")).unwrap();
    std::fs::write(stage.join("acme/secret.txt"), "plaintext").unwrap();
    std::fs::write(workspace.join("mine.txt"), "mine").unwrap();
    let mut last = None;
    for start in 1..=2 {
        let h = harness(|c| {
            c.paths.state_db = db.clone();
            c.paths.workspace = workspace.clone();
        })
        .await;
        let answers = command_results(&h.outbox().await);
        assert_eq!(answers.len(), 1, "start {start}: {answers:?}");
        assert_eq!(error_code(&answers[0]), Some("interrupted"));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while h.store.kv("workspace_cleanup").await.unwrap().as_deref() != Some("") {
            assert!(tokio::time::Instant::now() < deadline, "never cleaned");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        last = Some(h);
    }
    assert!(!stage.exists());
    assert!(workspace.join("mine.txt").exists());
    assert!(last.unwrap().alerts().await.is_empty());
    let _ = std::fs::remove_dir_all(&disk);
}

/// A staging directory that cannot be removed is told to the operator, and stays noted for the next
/// start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_that_fails_is_told_and_tried_at_the_next_start() {
    let db = stopped_while("restore_workspace").await;
    // No directory can be listed here.
    let blocked = db.with_file_name("workspace");
    std::fs::write(&blocked, "a file").unwrap();
    let h = harness(|c| {
        c.paths.state_db = db.clone();
        c.paths.workspace = blocked.clone();
    })
    .await;
    h.wait_alert("workspace.cleanup_failed", 60 * MIN).await;
    let noted = h.store.kv("workspace_cleanup").await.unwrap();
    assert_eq!(noted.as_deref(), Some("1"));
}
