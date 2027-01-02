use std::time::Duration;

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    Applied, ExecOutput, ExecRequest, IdempotencyKey, LogQuery, MetricsQuery, Observed, PlanAction,
    ProcessState, Subject, TargetCx, TargetError, TargetKind, TargetRow, WorkloadTarget,
    conformance,
};
use serde_json::json;

use super::{CRASH_LOOP_AFTER, Effects, NORMAL_TICKS, Profile, SLOW_TICKS, WorkloadFake};

const V1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const V2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn process(name: &str, digest: &str, replicas: u32, behavior: &str) -> serde_json::Value {
    json!({
        "name": name,
        "image": { "registry": "registry.ever.test", "repository": "app", "digest": digest },
        "env": [{ "name": conformance::BEHAVIOR_ENV, "value": behavior }],
        "replicas": replicas,
    })
}

fn web(digest: &str, replicas: u32) -> Workload {
    serde_json::from_value(json!({
        "processes": [process("web", digest, replicas, conformance::HEALTHY)],
    }))
    .unwrap()
}

fn web_and_worker(digest: &str) -> Workload {
    serde_json::from_value(json!({
        "processes": [
            process("web", digest, 1, conformance::HEALTHY),
            process("worker", digest, 1, conformance::HEALTHY),
        ],
    }))
    .unwrap()
}

fn key(text: &str) -> IdempotencyKey {
    IdempotencyKey::new(text).unwrap()
}

struct Rig {
    fake: WorkloadFake,
    target: TargetRow,
    subject: Subject,
    cx: TargetCx,
}

impl Rig {
    fn new(config: serde_json::Value) -> Self {
        let mut target = TargetRow::new(
            format!("tgt_{}", ulid::Ulid::new()),
            TargetKind::Fake,
            "fake",
        );
        target.config = config;
        Self {
            fake: WorkloadFake::new(),
            target,
            subject: Subject::new(WorkspaceId::new(), "prj_1", "env_1", "res_1"),
            cx: TargetCx::new(),
        }
    }

    fn with(profile: Profile) -> Self {
        let rig = Self::new(json!({}));
        rig.fake.set_profile(&rig.target.id, profile);
        rig
    }

    async fn observe(&self) -> Result<Observed, TargetError> {
        self.fake
            .observe(&self.cx, &self.target, &self.subject)
            .await
    }

    async fn apply(&self, desired: &Workload, key_text: &str) -> Result<Applied, TargetError> {
        let observed = Observed::absent(self.subject.clone());
        let observed = self.observe().await.unwrap_or(observed);
        let plan = self
            .fake
            .plan(&self.cx, &self.target, desired, &observed)
            .await?;
        self.fake
            .apply(&self.cx, &self.target, &plan, key(key_text))
            .await
    }

    fn effects(&self) -> Effects {
        self.fake.effects(&self.target.id)
    }

    /// Observes until the workload converged; how many observations it took.
    async fn settle(&self, desired: &Workload) -> u32 {
        for n in 1..=50 {
            if self.observe().await.is_ok_and(|o| o.converged(desired)) {
                return n;
            }
        }
        panic!("the workload never converged");
    }
}

#[tokio::test]
async fn a_jobs_process_never_runs_on_its_own_and_converges_at_zero_replicas() {
    let rig = Rig::with(Profile::Normal);
    let mut job = process("nightly", V1, 0, conformance::HEALTHY);
    job["restart"] = json!("never");
    let desired: Workload = serde_json::from_value(json!({ "processes": [job] })).unwrap();
    rig.apply(&desired, "k1").await.unwrap();
    rig.settle(&desired).await;
    let observed = rig.observe().await.unwrap();
    let nightly = observed.process("nightly").unwrap();
    assert_eq!(nightly.state, ProcessState::Running);
    assert_eq!((nightly.desired_replicas, nightly.ready_replicas), (0, 0));
    assert!(nightly.last_exit.is_none());
}

#[tokio::test]
async fn normal_a_process_is_ready_only_after_it_was_observed() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 2);
    assert!(rig.observe().await.unwrap().is_absent());

    let applied = rig.apply(&v1, "k1").await.unwrap();
    assert_eq!(applied.changed, ["web"]);
    assert!(!applied.replayed);

    // Applied is not running: the first observation still sees it starting.
    let first = rig.observe().await.unwrap();
    let web = first.process("web").unwrap();
    assert_eq!(web.state, ProcessState::Starting);
    assert_eq!((web.desired_replicas, web.ready_replicas), (2, 0));
    assert!(!first.converged(&v1));
    assert_eq!(rig.settle(&v1).await, NORMAL_TICKS - 1);
    assert_eq!(
        rig.fake
            .serving(&rig.target.id, &rig.subject, "web")
            .as_deref(),
        Some(V1)
    );

    let effects = rig.effects();
    assert_eq!(
        (effects.created, effects.applies, effects.replays),
        (1, 1, 0)
    );
    assert_eq!(effects.writes(), 1);
}

#[tokio::test]
async fn plans_and_observations_write_nothing() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 1);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    let before = rig.effects();

    // A dry run: observe, plan the next release, read logs, metrics and the export.
    let observed = rig.observe().await.unwrap();
    let plan = rig
        .fake
        .plan(&rig.cx, &rig.target, &web(V2, 3), &observed)
        .await
        .unwrap();
    assert_eq!(plan.process("web").unwrap().action, PlanAction::Replace);
    rig.fake
        .logs(&rig.cx, &rig.target, &rig.subject, LogQuery::default())
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    rig.fake
        .metrics(&rig.cx, &rig.target, &rig.subject, MetricsQuery::default())
        .await
        .unwrap();
    rig.fake
        .export(&rig.cx, &rig.target, &rig.subject)
        .await
        .unwrap();

    let after = rig.effects();
    assert_eq!(
        after.writes(),
        before.writes(),
        "a dry run changed the target"
    );
    assert_eq!(after.plans, before.plans + 1);
    // Control: applying that plan does write.
    rig.fake
        .apply(&rig.cx, &rig.target, &plan, key("k2"))
        .await
        .unwrap();
    assert_eq!(rig.effects().writes(), before.writes() + 1);
}

#[tokio::test(start_paused = true)]
async fn slow_calls_take_time_and_readiness_takes_more_observations() {
    let rig = Rig::with(Profile::Slow);
    let v1 = web(V1, 1);
    let started = tokio::time::Instant::now();
    rig.apply(&v1, "k1").await.unwrap();
    // observe, plan and apply each waited.
    assert!(started.elapsed() >= Profile::SLOW_LATENCY * 3);
    let took = rig.settle(&v1).await;
    assert_eq!(took, SLOW_TICKS);
    const { assert!(SLOW_TICKS > NORMAL_TICKS) };
}

/// Applies with retries, as a caller must: the same key until the target answers.
async fn apply_until_done(rig: &Rig, desired: &Workload, key_text: &str) -> (Applied, u32) {
    let mut failures = 0;
    loop {
        match rig.apply(desired, key_text).await {
            Ok(applied) => return (applied, failures),
            Err(TargetError::Transient(_)) => failures += 1,
            Err(other) => panic!("{other}"),
        }
        assert!(failures < 200, "the fake never let the apply through");
    }
}

#[tokio::test]
async fn flaky_fails_some_calls_and_every_change_still_happens_once() {
    let rig = Rig::new(json!({ "profile": "flaky", "p": 0.6, "seed": 7 }));
    let mut failures = 0;
    for round in 0..10 {
        let desired = web(if round % 2 == 0 { V1 } else { V2 }, 1);
        let (_, failed) = apply_until_done(&rig, &desired, &format!("k{round}")).await;
        failures += failed;
    }
    let effects = rig.effects();
    assert!(failures > 0 && effects.faults > 0, "p = 0.6 never failed");
    // Ten releases: one create and nine replaces, however many attempts each took.
    assert_eq!((effects.created, effects.replaced), (1, 9));

    // The same seed fails the same calls: a run repeats.
    let again = Rig::new(json!({ "profile": "flaky", "p": 0.6, "seed": 7 }));
    let mut failures_again = 0;
    for round in 0..10 {
        let desired = web(if round % 2 == 0 { V1 } else { V2 }, 1);
        failures_again += apply_until_done(&again, &desired, &format!("k{round}"))
            .await
            .1;
    }
    assert_eq!(failures, failures_again);

    // Control: with p = 0 nothing fails.
    let steady = Rig::new(json!({ "profile": "flaky", "p": 0.0 }));
    assert_eq!(apply_until_done(&steady, &web(V1, 1), "k").await.1, 0);
    assert_eq!(steady.effects().faults, 0);
}

#[tokio::test]
async fn crash_mid_apply_stops_halfway_and_a_retry_finishes_each_change_once() {
    let rig = Rig::with(Profile::CrashMidApply);
    let desired = web_and_worker(V1);

    let first = rig.apply(&desired, "k1").await;
    assert_eq!(
        first,
        Err(TargetError::Transient("crashed mid-apply".into()))
    );
    // Half of the two changes happened.
    assert_eq!(rig.effects().created, 1);
    assert_eq!(rig.observe().await.unwrap().processes.len(), 1);

    // The same key finishes the rest, and only the rest.
    let retried = rig.apply(&desired, "k1").await.unwrap();
    assert!(!retried.replayed);
    assert_eq!(retried.changed, ["web", "worker"]);
    assert_eq!(rig.effects().created, 2);
    rig.settle(&desired).await;

    // A finished key is a replay; a new key crashes once again.
    assert!(rig.apply(&desired, "k1").await.unwrap().replayed);
    assert_eq!(rig.effects().created, 2);
    let next = web_and_worker(V2);
    assert!(rig.apply(&next, "k2").await.is_err());
    assert!(rig.apply(&next, "k2").await.is_ok());
    assert_eq!(rig.effects().replaced, 2);
}

#[tokio::test(start_paused = true)]
async fn partition_is_unreachable_for_its_duration_then_answers() {
    let rig = Rig::with(Profile::Partition(Duration::from_secs(30)));
    assert!(matches!(
        rig.observe().await,
        Err(TargetError::Unreachable(_))
    ));
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(matches!(
        rig.apply(&web(V1, 1), "k1").await,
        Err(TargetError::Unreachable(_))
    ));
    assert_eq!(rig.effects().writes(), 0, "an unreachable target changed");
    tokio::time::advance(Duration::from_secs(2)).await;
    // The same key goes through once the partition is over.
    assert!(rig.apply(&web(V1, 1), "k1").await.is_ok());
    assert_eq!(rig.effects().created, 1);
}

#[tokio::test]
async fn a_cut_off_target_keeps_what_it_runs() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 1);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;

    rig.fake.set_reachable(&rig.target.id, false);
    assert!(matches!(
        rig.observe().await,
        Err(TargetError::Unreachable(_))
    ));
    assert_eq!(
        rig.fake
            .serving(&rig.target.id, &rig.subject, "web")
            .as_deref(),
        Some(V1),
        "the workload keeps serving while the target is cut off"
    );
    rig.fake.set_reachable(&rig.target.id, true);
    assert!(rig.observe().await.unwrap().converged(&v1));
}

#[tokio::test]
async fn a_replace_is_health_gated_and_the_previous_definition_keeps_serving() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 1);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    let serving = || rig.fake.serving(&rig.target.id, &rig.subject, "web");

    // A release whose probe never passes: the old image keeps answering.
    let broken: Workload = serde_json::from_value(json!({
        "processes": [process("web", V2, 1, conformance::PROBE_FAILS)],
    }))
    .unwrap();
    rig.apply(&broken, "k2").await.unwrap();
    for _ in 0..5 {
        let now = rig.observe().await.unwrap();
        assert!(!now.converged(&broken));
        assert_eq!(serving().as_deref(), Some(V1));
        assert!(
            now.process("web")
                .unwrap()
                .condition("serving")
                .unwrap()
                .status
        );
    }
    assert_eq!(
        rig.observe().await.unwrap().process("web").unwrap().state,
        ProcessState::NotReady
    );

    // Rolling back to what still serves needs no start: ready at the next observation.
    rig.apply(&v1, "k3").await.unwrap();
    assert!(rig.observe().await.unwrap().converged(&v1));
    assert_eq!(serving().as_deref(), Some(V1));

    // Control: a healthy release does take over, after it became ready.
    let v2 = web(V2, 1);
    rig.apply(&v2, "k4").await.unwrap();
    assert_eq!(
        serving().as_deref(),
        Some(V1),
        "the new image is not ready yet"
    );
    rig.settle(&v2).await;
    assert_eq!(serving().as_deref(), Some(V2));
}

#[tokio::test]
async fn a_crash_loop_is_degraded_and_never_serves() {
    let rig = Rig::with(Profile::Normal);
    let crashing: Workload = serde_json::from_value(json!({
        "processes": [process("web", V1, 1, conformance::CRASH_LOOP)],
    }))
    .unwrap();
    rig.apply(&crashing, "k1").await.unwrap();
    let mut last = rig.observe().await.unwrap();
    for _ in 0..CRASH_LOOP_AFTER {
        last = rig.observe().await.unwrap();
    }
    let web = last.process("web").unwrap();
    assert_eq!(web.state, ProcessState::Degraded);
    assert!(web.restarts >= CRASH_LOOP_AFTER);
    assert_eq!(web.last_exit.as_ref().unwrap().code, 1);
    assert!(
        rig.fake
            .serving(&rig.target.id, &rig.subject, "web")
            .is_none()
    );
}

#[tokio::test]
async fn destroy_is_idempotent_and_keeps_other_workloads() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web_and_worker(V1);
    rig.apply(&v1, "k1").await.unwrap();
    let other = Subject::new(rig.subject.workspace, "prj_1", "env_1", "res_2");
    let plan = rig
        .fake
        .plan(&rig.cx, &rig.target, &v1, &Observed::absent(other.clone()))
        .await
        .unwrap();
    rig.fake
        .apply(&rig.cx, &rig.target, &plan, key("k2"))
        .await
        .unwrap();

    let destroy = |k: &'static str| rig.fake.destroy(&rig.cx, &rig.target, &rig.subject, key(k));
    destroy("d1").await.unwrap();
    assert!(rig.observe().await.unwrap().is_absent());
    assert_eq!(rig.effects().deleted, 2);
    destroy("d1").await.unwrap();
    destroy("d2").await.unwrap();
    assert_eq!(
        rig.effects().deleted,
        2,
        "destroying what is gone changed something"
    );
    assert_eq!(
        rig.fake
            .observe(&rig.cx, &rig.target, &other)
            .await
            .unwrap()
            .processes
            .len(),
        2
    );
    assert!(matches!(
        rig.fake.export(&rig.cx, &rig.target, &rig.subject).await,
        Err(TargetError::Invalid(_))
    ));
}

#[tokio::test]
async fn a_verb_whose_capability_is_false_answers_unsupported() {
    let rig = Rig::new(json!({
        "capabilities": { "arch": ["x86_64"], "protocols": { "tcp": true }, "max_replicas": 1 },
    }));
    let caps = rig.fake.capabilities(&rig.target);
    assert!(!caps.exec && !caps.logs && !caps.metrics && !caps.protocols.udp);
    let unsupported = |e: TargetError| matches!(e, TargetError::Unsupported(_));
    assert!(unsupported(
        rig.fake
            .logs(&rig.cx, &rig.target, &rig.subject, LogQuery::default())
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        rig.fake
            .exec(
                &rig.cx,
                &rig.target,
                &rig.subject,
                ExecRequest::command("web", &["true"])
            )
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        rig.fake
            .metrics(&rig.cx, &rig.target, &rig.subject, MetricsQuery::default())
            .await
            .unwrap_err()
    ));
    // More replicas than the target runs is refused in the plan.
    assert!(matches!(
        rig.apply(&web(V1, 2), "k1").await,
        Err(TargetError::Invalid(_))
    ));
    // Control: the fake's own capabilities claim all three, and one replica plans.
    let full = Rig::new(json!({}));
    let caps = full.fake.capabilities(&full.target);
    assert!(caps.exec && caps.logs && caps.metrics);
    assert!(rig.apply(&web(V1, 1), "k1").await.is_ok());
}

#[test]
fn profiles_are_read_from_the_target_config() {
    assert_eq!(Profile::from_config(&json!({})), Profile::Normal);
    assert_eq!(
        Profile::from_config(&json!({ "profile": "slow" })),
        Profile::Slow
    );
    assert_eq!(
        Profile::from_config(&json!({ "profile": "flaky", "p": 0.5 })),
        Profile::Flaky(0.5)
    );
    assert_eq!(
        Profile::from_config(&json!({ "profile": "crash-mid-apply" })),
        Profile::CrashMidApply
    );
    assert_eq!(
        Profile::from_config(&json!({ "profile": "partition", "partition_ms": 50 })),
        Profile::Partition(Duration::from_millis(50))
    );
    assert_eq!(
        Profile::from_config(&json!({ "profile": "chaos" })),
        Profile::Normal
    );
}

#[tokio::test]
async fn applies_and_destroys_count_as_acting_on_a_target() {
    let rig = Rig::with(Profile::Normal);
    let workspace = rig.subject.workspace.to_string();
    let before = crate::calls_in(&workspace);
    // Reading is not acting.
    rig.observe().await.unwrap();
    let plan = rig
        .fake
        .plan(
            &rig.cx,
            &rig.target,
            &web(V1, 1),
            &Observed::absent(rig.subject.clone()),
        )
        .await
        .unwrap();
    assert_eq!(crate::calls_in(&workspace), before);
    rig.fake
        .apply(&rig.cx, &rig.target, &plan, key("k1"))
        .await
        .unwrap();
    rig.fake
        .destroy(&rig.cx, &rig.target, &rig.subject, key("d1"))
        .await
        .unwrap();
    assert_eq!(crate::calls_in(&workspace), before + 2);
}

#[tokio::test]
async fn an_apply_reconciles_whatever_the_plan_was_made_from() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web_and_worker(V1);
    // A plan made while nothing ran…
    let stale = rig
        .fake
        .plan(
            &rig.cx,
            &rig.target,
            &v1,
            &Observed::absent(rig.subject.clone()),
        )
        .await
        .unwrap();
    // …is applied after another apply already created `web` at another image.
    rig.apply(&web(V2, 1), "k1").await.unwrap();
    assert_eq!(rig.effects().created, 1);
    let applied = rig
        .fake
        .apply(&rig.cx, &rig.target, &stale, key("k2"))
        .await
        .unwrap();
    // The target ends at the plan's workload: `web` replaced (not created twice), `worker` new.
    assert_eq!(applied.changed, ["web", "worker"]);
    let effects = rig.effects();
    assert_eq!((effects.created, effects.replaced), (2, 1));
    rig.settle(&v1).await;

    // And a plan whose lines say "nothing to do" still reconciles when the target moved on.
    let observed = rig.observe().await.unwrap();
    let noop = rig
        .fake
        .plan(&rig.cx, &rig.target, &v1, &observed)
        .await
        .unwrap();
    assert!(noop.is_noop());
    rig.apply(&web_and_worker(V2), "k3").await.unwrap();
    rig.fake
        .apply(&rig.cx, &rig.target, &noop, key("k4"))
        .await
        .unwrap();
    rig.settle(&v1).await;
    assert!(noop.base != rig.observe().await.unwrap().fingerprint() || noop.is_based_on(&observed));
}

#[tokio::test]
async fn a_replace_reports_the_definition_it_replaces() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 2);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    let v2 = web(V2, 2);
    rig.apply(&v2, "k2").await.unwrap();
    let rolling = rig.observe().await.unwrap();
    let process = rolling.process("web").unwrap();
    // The new definition is reported, with none of its replicas ready yet…
    assert_eq!(process.image_digest.as_deref(), Some(V2));
    assert_eq!(process.ready_replicas, 0);
    assert!(!rolling.converged(&v2) && !process.is_ready());
    // …and the old one, still serving, as `previous`.
    let previous = process.previous.as_ref().unwrap();
    assert_eq!(previous.image_digest.as_deref(), Some(V1));
    assert_eq!(previous.ready_replicas, 2);
    assert_eq!(previous.spec_hash, v1.process_hashes().remove("web"));
    assert!(process.is_serving());
    // Once the new one is ready nothing is left of the old.
    rig.settle(&v2).await;
    assert!(
        rig.observe()
            .await
            .unwrap()
            .process("web")
            .unwrap()
            .previous
            .is_none()
    );
}

#[tokio::test]
async fn capabilities_that_do_not_parse_claim_nothing() {
    // A typo next to a real key: the document is refused, so nothing is claimed (never
    // "everything").
    let rig = Rig::new(json!({ "capabilities": { "exec": false, "logz": true } }));
    let caps = rig.fake.capabilities(&rig.target);
    assert!(!caps.exec && !caps.logs && !caps.protocols.udp && !caps.volumes.any());
    // Control: without the key the fake claims its own full set.
    let full = Rig::new(json!({}));
    assert!(full.fake.capabilities(&full.target).logs);
}

async fn exec_out(rig: &Rig, command: &[&str]) -> (String, Option<i32>) {
    let mut session = rig
        .fake
        .exec(
            &rig.cx,
            &rig.target,
            &rig.subject,
            ExecRequest::command("web", command),
        )
        .await
        .unwrap();
    let mut out = String::new();
    let mut code = None;
    while let Some(frame) = session.next().await {
        match frame {
            ExecOutput::Stdout(bytes) | ExecOutput::Stderr(bytes) => {
                out.push_str(&String::from_utf8_lossy(&bytes));
            }
            ExecOutput::Exit(c) => code = Some(c),
        }
    }
    (out, code)
}

#[tokio::test]
async fn exec_runs_the_commands_of_the_conformance_image() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 1);
    // Nothing runs yet: exec is refused for good.
    assert!(matches!(
        rig.fake
            .exec(
                &rig.cx,
                &rig.target,
                &rig.subject,
                ExecRequest::command("web", &["true"])
            )
            .await,
        Err(TargetError::Invalid(_))
    ));
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;

    assert_eq!(
        exec_out(&rig, &["echo", "a", "b"]).await,
        ("a b\n".into(), Some(0))
    );
    assert_eq!(
        exec_out(&rig, &["printenv", conformance::BEHAVIOR_ENV]).await,
        (format!("{}\n", conformance::HEALTHY), Some(0))
    );
    assert_eq!(
        exec_out(&rig, &["printenv", "NOT_SET"]).await,
        (String::new(), Some(1))
    );
    assert_eq!(exec_out(&rig, &["false"]).await.1, Some(1));
    let (out, code) = exec_out(&rig, &["rm", "-rf", "/"]).await;
    assert_eq!((out.as_str(), code), ("rm: not found\n", Some(127)));
}

#[tokio::test]
async fn logs_tail_and_follow_start_from_the_end() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 1);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    let read = |query: LogQuery| async {
        rig.fake
            .logs(&rig.cx, &rig.target, &rig.subject, query)
            .await
            .unwrap()
            .collect()
            .await
            .unwrap()
    };
    let all = read(LogQuery::default()).await;
    assert!(all.len() >= 3, "{all:?}");
    let tail = read(LogQuery {
        tail: Some(2),
        ..LogQuery::default()
    })
    .await;
    assert_eq!(tail, all[all.len() - 2..]);

    // A live tail of nothing: only what is written from now on arrives, never the history.
    let mut live = rig
        .fake
        .logs(
            &rig.cx,
            &rig.target,
            &rig.subject,
            LogQuery {
                tail: Some(0),
                follow: true,
                limit: Some(1),
                ..LogQuery::default()
            },
        )
        .await
        .unwrap();
    // Scaling writes a new line.
    rig.apply(&web(V1, 2), "k2").await.unwrap();
    let fresh = tokio::time::timeout(Duration::from_mins(1), live.next())
        .await
        .expect("the followed stream delivers the new line")
        .unwrap()
        .unwrap();
    assert_eq!(fresh.message, "replicas 1 → 2");
    assert!(all.iter().all(|old| old.cursor < fresh.cursor));
    // The limit of one line ends the stream.
    assert!(
        tokio::time::timeout(Duration::from_mins(1), live.next())
            .await
            .unwrap()
            .is_none()
    );

    // A cursor from before a destroy still resumes after the workload is created again.
    let last = all.last().unwrap().cursor.clone();
    rig.fake
        .destroy(&rig.cx, &rig.target, &rig.subject, key("d1"))
        .await
        .unwrap();
    rig.apply(&v1, "k3").await.unwrap();
    let resumed = read(LogQuery {
        after: Some(last.clone()),
        ..LogQuery::default()
    })
    .await;
    assert!(!resumed.is_empty() && resumed.iter().all(|l| l.cursor > last));
}

#[tokio::test]
async fn an_export_is_what_the_target_holds_now() {
    let rig = Rig::with(Profile::CrashMidApply);
    let v1 = web_and_worker(V1);
    assert!(rig.apply(&v1, "k1").await.is_err());
    rig.apply(&v1, "k1").await.unwrap();
    // The next apply stops halfway: `web` is already at the new image, `worker` is not.
    let v2 = web_and_worker(V2);
    assert!(rig.apply(&v2, "k2").await.is_err());
    let export = rig
        .fake
        .export(&rig.cx, &rig.target, &rig.subject)
        .await
        .unwrap()
        .workload()
        .unwrap();
    let digests: Vec<&str> = export
        .processes
        .iter()
        .map(|p| p.image.digest.as_str())
        .collect();
    assert_eq!(digests, [V2, V1]);
    // Finished, the export is the workload applied, byte for byte.
    rig.apply(&v2, "k2").await.unwrap();
    let export = rig
        .fake
        .export(&rig.cx, &rig.target, &rig.subject)
        .await
        .unwrap()
        .workload()
        .unwrap();
    assert_eq!(export.hash(), v2.hash());
}

#[tokio::test]
async fn metrics_bound_a_far_away_window() {
    let rig = Rig::with(Profile::Normal);
    let v1 = web(V1, 1);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    let metrics = rig
        .fake
        .metrics(
            &rig.cx,
            &rig.target,
            &rig.subject,
            MetricsQuery {
                to_unix: Some(i64::MAX),
                from_unix: Some(i64::MAX - 120),
                ..MetricsQuery::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(metrics.series.len(), 2);
    assert_eq!(metrics.series[0].points.len(), 3);
}

/// `web` (`digest`) mounting the named volume `data` (`size` MiB, read-only when asked) at
/// `/data` and a tmpfs at `/scratch` (spec 034 / H13).
fn with_volumes(digest: &str, size: u32, read_only: bool) -> Workload {
    let mut web = process("web", digest, 1, conformance::HEALTHY);
    web["mounts"] = json!([
        { "volume": "data", "path": "/data", "read_only": read_only },
        { "volume": "scratch", "path": "/scratch" }
    ]);
    serde_json::from_value(json!({
        "processes": [web],
        "volumes": [
            { "name": "data", "size_mib": size },
            { "name": "scratch", "kind": "tmpfs", "size_mib": 8 }
        ],
    }))
    .unwrap()
}

fn data_ref(name: &str) -> ever_one_deploy_api::volume_target::VolumeRef {
    serde_json::from_value(json!({
        "id": "res_1", "external_name": name, "driver": "fake", "size_gib": 1
    }))
    .unwrap()
}

/// A-H13-2 on the fake: a named volume's data outlives a replace and a destroy of its consumer;
/// the consumer's tmpfs does not (control); only a volume delete removes the data.
#[tokio::test]
async fn a_named_volume_outlives_its_consumer_and_its_tmpfs_does_not() {
    use ever_one_deploy_api::volume_target::{VolumeState, VolumeTarget};
    let rig = Rig::with(Profile::Normal);
    let (target, subject) = (rig.target.id.clone(), rig.subject.clone());
    let v1 = with_volumes(V1, 64, false);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    for path in ["/data/marker", "/scratch/marker", "/tmp/marker"] {
        rig.fake
            .write_file(&target, &subject, "web", path, b"kept")
            .unwrap();
    }
    let v2 = with_volumes(V2, 64, false);
    rig.apply(&v2, "k2").await.unwrap();
    rig.settle(&v2).await;
    let read = |path| rig.fake.read_file(&target, &subject, "web", path).unwrap();
    assert_eq!(read("/data/marker").as_deref(), Some(&b"kept"[..]));
    assert_eq!(
        read("/scratch/marker"),
        None,
        "a tmpfs goes with its container"
    );
    assert_eq!(
        read("/tmp/marker"),
        None,
        "so does the container's own disk"
    );

    let name = "ever-res_1-data";
    let volume = data_ref(name);
    let at = rig
        .fake
        .inspect(&rig.cx, &rig.target, &volume)
        .await
        .unwrap();
    assert_eq!(
        (at.state, at.used_bytes, at.consumers.len()),
        (VolumeState::Available, Some(4), 1)
    );
    // Deleting a mounted volume is refused.
    assert!(
        rig.fake
            .delete(&rig.cx, &rig.target, &volume, key("d1"))
            .await
            .is_err()
    );

    rig.fake
        .destroy(&rig.cx, &rig.target, &rig.subject, key("x1"))
        .await
        .unwrap();
    assert_eq!(
        rig.fake.volume_names(&target),
        [name],
        "destroy keeps the data"
    );
    rig.apply(&v1, "k3").await.unwrap();
    rig.settle(&v1).await;
    assert_eq!(
        read("/data/marker").as_deref(),
        Some(&b"kept"[..]),
        "a new consumer finds it"
    );

    rig.fake
        .destroy(&rig.cx, &rig.target, &rig.subject, key("x2"))
        .await
        .unwrap();
    rig.fake
        .delete(&rig.cx, &rig.target, &volume, key("d2"))
        .await
        .unwrap();
    assert_eq!(rig.fake.volume_names(&target), Vec::<String>::new());
    assert!(
        rig.fake
            .inspect(&rig.cx, &rig.target, &volume)
            .await
            .is_err()
    );
    // Deleting again is a success.
    rig.fake
        .delete(&rig.cx, &rig.target, &volume, key("d3"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_named_volume_grows_and_never_shrinks() {
    let rig = Rig::with(Profile::Normal);
    rig.apply(&with_volumes(V1, 128, false), "k1")
        .await
        .unwrap();
    rig.apply(&with_volumes(V1, 256, false), "k2")
        .await
        .unwrap();
    let err = rig
        .apply(&with_volumes(V1, 64, false), "k3")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, TargetError::Invalid(m) if m.contains("only grow")),
        "{err:?}"
    );
}

/// Decision 27's wipe on the fake target: refused under a consumer, then every file goes and the
/// volume stays (its size and its snapshots); a wipe of an empty volume is a success.
#[tokio::test]
async fn a_wipe_empties_the_volume_in_place() {
    use ever_one_deploy_api::volume_target::{
        Consistency, RestoreSpec, SnapshotReason, SnapshotSpec, VolumeTarget,
    };
    let rig = Rig::with(Profile::Normal);
    let (target, subject) = (rig.target.id.clone(), rig.subject.clone());
    let v1 = with_volumes(V1, 64, false);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    rig.fake
        .write_file(&target, &subject, "web", "/data/a", b"one")
        .unwrap();
    let volume = data_ref("ever-res_1-data");
    let spec = SnapshotSpec {
        id: "snap_1".into(),
        consistency: Consistency::Crash,
        reason: SnapshotReason::PreReset,
    };
    let snapshot = rig
        .fake
        .snapshot(&rig.cx, &rig.target, &volume, &spec)
        .await
        .unwrap();
    let err = rig
        .fake
        .wipe(&rig.cx, &rig.target, &volume)
        .await
        .unwrap_err();
    assert!(matches!(err, TargetError::Invalid(_)), "{err:?}");
    rig.fake
        .destroy(&rig.cx, &rig.target, &rig.subject, key("x1"))
        .await
        .unwrap();
    for _ in 0..2 {
        rig.fake.wipe(&rig.cx, &rig.target, &volume).await.unwrap();
    }
    rig.apply(&v1, "k2").await.unwrap();
    rig.settle(&v1).await;
    let read = |rig: &Rig| {
        rig.fake
            .read_file(&target, &subject, "web", "/data/a")
            .unwrap()
    };
    assert_eq!(read(&rig), None, "the file went");
    rig.fake
        .destroy(&rig.cx, &rig.target, &rig.subject, key("x2"))
        .await
        .unwrap();
    rig.fake
        .restore(
            &rig.cx,
            &rig.target,
            &volume,
            &RestoreSpec {
                snapshot,
                into: None,
            },
        )
        .await
        .unwrap();
    rig.apply(&v1, "k3").await.unwrap();
    rig.settle(&v1).await;
    assert_eq!(
        read(&rig).as_deref(),
        Some(&b"one"[..]),
        "its snapshot stayed"
    );
}

#[tokio::test]
async fn snapshots_restore_and_read_only_mounts_refuse_writes() {
    use ever_one_deploy_api::volume_target::{
        Consistency, RestoreSpec, SnapshotReason, SnapshotSpec, VolumeTarget,
    };
    let rig = Rig::with(Profile::Normal);
    let (target, subject) = (rig.target.id.clone(), rig.subject.clone());
    let v1 = with_volumes(V1, 64, false);
    rig.apply(&v1, "k1").await.unwrap();
    rig.settle(&v1).await;
    rig.fake
        .write_file(&target, &subject, "web", "/data/a", b"one")
        .unwrap();
    let volume = data_ref("ever-res_1-data");
    let spec = SnapshotSpec {
        id: "snap_1".into(),
        consistency: Consistency::Crash,
        reason: SnapshotReason::Manual,
    };
    let snapshot = rig
        .fake
        .snapshot(&rig.cx, &rig.target, &volume, &spec)
        .await
        .unwrap();
    // Taken again under the same id, it is the same snapshot.
    let again = rig
        .fake
        .snapshot(&rig.cx, &rig.target, &volume, &spec)
        .await
        .unwrap();
    assert_eq!(snapshot, again);
    rig.fake
        .write_file(&target, &subject, "web", "/data/a", b"two")
        .unwrap();
    let restore = RestoreSpec {
        snapshot,
        into: None,
    };
    assert!(
        rig.fake
            .restore(&rig.cx, &rig.target, &volume, &restore)
            .await
            .is_err(),
        "a mounted volume is not restored under its consumer"
    );
    rig.fake
        .destroy(&rig.cx, &rig.target, &rig.subject, key("x1"))
        .await
        .unwrap();
    rig.fake
        .restore(&rig.cx, &rig.target, &volume, &restore)
        .await
        .unwrap();
    let ro = with_volumes(V1, 64, true);
    rig.apply(&ro, "k2").await.unwrap();
    rig.settle(&ro).await;
    let read = rig
        .fake
        .read_file(&target, &subject, "web", "/data/a")
        .unwrap();
    assert_eq!(read.as_deref(), Some(&b"one"[..]));
    assert!(
        rig.fake
            .write_file(&target, &subject, "web", "/data/b", b"x")
            .is_err(),
        "a read-only mount refuses writes"
    );
}
