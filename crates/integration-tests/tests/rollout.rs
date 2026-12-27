//! Spec 024 / H03: the `deployments.rollout` program on the engine's harness (real Postgres, a fake
//! clock, crash injection) against the in-memory fake target. The platform around the program
//! (releases, the resource, deployment rows) is an in-memory stand-in here; the server's e2e suite
//! runs the same program over the real plugins.
//!
//! Without `DATABASE_URL` the tests skip.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::many_single_char_names,
    missing_docs,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    Applied, Capabilities, Condition, DELIVERED, ExecRequest, ExecSession, ExportArtifacts,
    IdempotencyKey, LogQuery, LogStream, MetricSeries, MetricsQuery, Observed, PROPOSED, Plan,
    ProcessObserved, ProcessState, ROLLOUT_FAILED, Subject, TargetCx, TargetError, TargetKind,
    TargetRow, WorkloadTarget,
};
use ever_one_plugin_deploy_fake::workload::{Profile, WorkloadFake};
use ever_one_plugin_deployments::rollout::{
    POLL, PROPOSAL_POLL, Progress, ReleaseView, ResourceView, Rollout, RolloutPorts, RolloutState,
};
use ever_one_programs::harness::ProgramHarness;
use ever_one_programs::{CANCEL, Point, ProgramId, StartOptions, Status, WaitReason};
use serde_json::json;

const RESOURCE: &str = "res_01jcrollout0000000000000000";
const STEPS: [&str; 6] = ["resolve", "plan", "apply", "wait_ready", "switch", "retire"];

fn digest(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

fn workload(n: u8) -> Workload {
    serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": { "registry": "registry.ever.test", "repository": "app", "digest": digest(n) },
            "replicas": 2,
        }],
    }))
    .unwrap()
}

/// A stack of two processes: `migrate` (image `gate`, the rollout's gate process) and `api` (image
/// `api`, two replicas).
fn stack(gate: u8, api: u8) -> Workload {
    let image = |n: u8| json!({ "registry": "registry.ever.test", "repository": "app", "digest": digest(n) });
    serde_json::from_value(json!({
        "processes": [
            { "name": "migrate", "image": image(gate), "replicas": 1 },
            { "name": "api", "image": image(api), "replicas": 2 },
        ],
    }))
    .unwrap()
}

/// One deployment row, as the stand-in keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    status: &'static str,
    release: String,
    target: Option<String>,
    /// The order it went live in.
    live_seq: Option<u64>,
    message: Option<String>,
}

#[derive(Default)]
struct Inner {
    releases: BTreeMap<String, ReleaseView>,
    target: Option<String>,
    generation: i64,
    rows: BTreeMap<String, Row>,
    current: Option<String>,
    observed_generation: i64,
    seq: u64,
    /// Every report, in order: `(deployment, progress)`.
    reports: Vec<(String, Progress)>,
}

/// The platform around the program, in memory.
struct World {
    workspace: WorkspaceId,
    fake: WorkloadFake,
    /// The target behind every `tgt_ending_…` id: the fake, ending rollouts itself when set.
    ending: Arc<Ending>,
    /// The target behind every `tgt_handed_…` id.
    handed: Arc<Handed>,
    inner: Mutex<Inner>,
}

/// A target that hands a release on to a person instead of running it (spec 028 decisions 28
/// and 29), as a `GitOps` repository without an observer does: an apply opens a change request;
/// until it is merged the release is `proposed`, after it `delivered`, never seen running.
#[derive(Default)]
struct Handed {
    inner: Mutex<HandedInner>,
}

#[derive(Default)]
struct HandedInner {
    /// The workload of the open change request.
    open: Option<Workload>,
    /// The workload merged last.
    merged: Option<Workload>,
    /// Change requests opened.
    opened: u32,
    destroys: u32,
    /// Why each withdrawn change request was closed.
    withdrawn: Vec<String>,
    /// Every look fails with a refusal that never passes.
    broken: bool,
}

impl Handed {
    fn lock(&self) -> std::sync::MutexGuard<'_, HandedInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A person merges the open change request.
    fn merge(&self) {
        let mut inner = self.lock();
        let open = inner.open.take().expect("an open change request");
        inner.merged = Some(open);
    }

    fn seen(subject: &Subject, workload: &Workload, state: ProcessState, kind: &str) -> Observed {
        let hashes = workload.process_hashes();
        let mut observed = Observed::absent(subject.clone());
        observed.processes = workload
            .processes
            .iter()
            .map(|p| ProcessObserved {
                name: p.name.clone(),
                spec_hash: hashes.get(&p.name).cloned(),
                template_hash: None,
                desired_replicas: p.replicas,
                ready_replicas: 0,
                previous: None,
                image_digest: Some(p.image.digest.clone()),
                restarts: 0,
                last_exit: None,
                state,
                conditions: vec![Condition {
                    kind: kind.to_owned(),
                    status: true,
                    reason: None,
                    message: Some("merged 0a1b2c".to_owned()),
                }],
            })
            .collect();
        observed
    }
}

#[async_trait]
impl WorkloadTarget for Handed {
    fn kind(&self) -> TargetKind {
        TargetKind::Gitops
    }

    fn capabilities(&self, _target: &TargetRow) -> Capabilities {
        Capabilities::default()
    }

    async fn plan(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        Ok(Plan::diff(desired, observed))
    }

    async fn apply(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        plan: &Plan,
        _key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        let mut inner = self.lock();
        let held = inner.open.as_ref().or(inner.merged.as_ref());
        if held != Some(&plan.desired) {
            inner.open = Some(plan.desired.clone());
            inner.opened += 1;
        }
        Ok(Applied::default())
    }

    async fn observe(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        let inner = self.lock();
        if inner.broken {
            return Err(TargetError::Invalid("the repository refused".into()));
        }
        Ok(match (&inner.open, &inner.merged) {
            (Some(open), _) => Self::seen(subject, open, ProcessState::Pending, PROPOSED),
            (None, Some(merged)) => Self::seen(subject, merged, ProcessState::Unknown, DELIVERED),
            (None, None) => Observed::absent(subject.clone()),
        })
    }

    async fn logs(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _query: LogQuery,
    ) -> Result<LogStream, TargetError> {
        Err(TargetError::unsupported("logs"))
    }

    async fn exec(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        Err(TargetError::unsupported("exec"))
    }

    async fn metrics(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        Err(TargetError::unsupported("metrics"))
    }

    async fn destroy(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        self.lock().destroys += 1;
        Ok(())
    }

    async fn export(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        Ok(ExportArtifacts::default())
    }

    async fn withdraw(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        why: &str,
    ) -> Result<bool, TargetError> {
        let mut inner = self.lock();
        if inner.open.take().is_none() {
            return Ok(false);
        }
        inner.withdrawn.push(why.to_owned());
        Ok(true)
    }
}

/// The fake target, which when `on` ends a rollout itself as a node agent does (spec 026 decision
/// 16, H05): a process of the release that is not ready carries `rollout-failed`, its cause and its
/// evidence.
struct Ending {
    fake: WorkloadFake,
    on: std::sync::atomic::AtomicBool,
}

impl Ending {
    fn set(&self, on: bool) {
        self.on.store(on, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl WorkloadTarget for Ending {
    fn kind(&self) -> TargetKind {
        self.fake.kind()
    }

    fn capabilities(&self, target: &TargetRow) -> Capabilities {
        self.fake.capabilities(target)
    }

    async fn plan(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        self.fake.plan(cx, target, desired, observed).await
    }

    async fn apply(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        plan: &Plan,
        key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        self.fake.apply(cx, target, plan, key).await
    }

    async fn observe(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        let mut observed = self.fake.observe(cx, target, subject).await?;
        if self.on.load(std::sync::atomic::Ordering::SeqCst) {
            for p in observed.processes.iter_mut().filter(|p| !p.is_ready()) {
                p.state = ProcessState::Degraded;
                p.conditions.push(Condition {
                    kind: ROLLOUT_FAILED.to_owned(),
                    status: true,
                    reason: Some("crash-loop".to_owned()),
                    message: Some("exit 1 after 3 restarts".to_owned()),
                });
            }
        }
        Ok(observed)
    }

    async fn logs(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: LogQuery,
    ) -> Result<LogStream, TargetError> {
        self.fake.logs(cx, target, subject, query).await
    }

    async fn exec(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        self.fake.exec(cx, target, subject, request).await
    }

    async fn metrics(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        self.fake.metrics(cx, target, subject, query).await
    }

    async fn destroy(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        self.fake.destroy(cx, target, subject, key).await
    }

    async fn export(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        self.fake.export(cx, target, subject).await
    }
}

impl World {
    fn new() -> Arc<Self> {
        let fake = WorkloadFake::new();
        Arc::new(Self {
            workspace: WorkspaceId::new(),
            ending: Arc::new(Ending {
                fake: fake.clone(),
                on: std::sync::atomic::AtomicBool::new(false),
            }),
            fake,
            handed: Arc::new(Handed::default()),
            inner: Mutex::new(Inner {
                generation: 1,
                ..Inner::default()
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new target of the fake's kind; the resource is not moved to it.
    fn target(name: &str) -> String {
        format!(
            "tgt_{name}_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        )
    }

    /// Places the resource (a change of placement bumps the generation).
    fn place(&self, target: &str) {
        let mut inner = self.lock();
        inner.target = Some(target.to_owned());
        inner.generation += 1;
    }

    /// Cuts release `id` of `workload`.
    fn release_of(&self, id: &str, workload: Workload) -> String {
        self.lock().releases.insert(
            id.to_owned(),
            ReleaseView {
                id: id.to_owned(),
                resource: RESOURCE.to_owned(),
                workload,
            },
        );
        id.to_owned()
    }

    /// Cuts release `n` (image `n`).
    fn release(&self, n: u8) -> String {
        let id = format!("rel_{n:02}");
        self.lock().releases.insert(
            id.clone(),
            ReleaseView {
                id: id.clone(),
                resource: RESOURCE.to_owned(),
                workload: workload(n),
            },
        );
        id
    }

    fn subject(&self) -> Subject {
        Subject::new(self.workspace, "prj_1", "env_1", RESOURCE)
    }

    fn row(&self, deployment: &str) -> Row {
        self.lock().rows.get(deployment).cloned().expect("the row")
    }

    /// The image answering for `web` on `target`.
    fn serving(&self, target: &str) -> Option<String> {
        self.fake.serving(target, &self.subject(), "web")
    }

    fn state(&self, release: &str, deployment: &str) -> RolloutState {
        self.lock().rows.insert(
            deployment.to_owned(),
            Row {
                status: "queued",
                release: release.to_owned(),
                target: None,
                live_seq: None,
                message: None,
            },
        );
        RolloutState::new(
            self.workspace,
            RESOURCE,
            release,
            deployment,
            Duration::from_mins(10),
        )
    }
}

#[async_trait]
impl RolloutPorts for World {
    async fn release(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ReleaseView>, OneError> {
        assert_eq!(workspace, self.workspace);
        Ok(self.lock().releases.get(id).cloned())
    }

    async fn resource(&self, id: &str) -> Result<Option<ResourceView>, OneError> {
        let inner = self.lock();
        Ok((id == RESOURCE).then(|| ResourceView {
            id: RESOURCE.to_owned(),
            workspace: self.workspace,
            project: "prj_1".to_owned(),
            environment: "env_1".to_owned(),
            target: inner.target.clone(),
            generation: inner.generation,
            deleted: false,
            instance: None,
        }))
    }

    async fn target(
        &self,
        id: &str,
    ) -> Result<Option<(TargetRow, Arc<dyn WorkloadTarget>)>, OneError> {
        if id.starts_with("tgt_handed") {
            let row = TargetRow::new(id, TargetKind::Gitops, id);
            return Ok(Some((row, self.handed.clone())));
        }
        if id.starts_with("tgt_ending") {
            let row = TargetRow::new(id, TargetKind::Fake, id);
            return Ok(Some((row, self.ending.clone())));
        }
        let row = TargetRow::new(id, TargetKind::Fake, id);
        Ok(Some((row, Arc::new(self.fake.clone()))))
    }

    async fn live(&self, resource: &str) -> Result<Option<(String, String)>, OneError> {
        assert_eq!(resource, RESOURCE);
        let inner = self.lock();
        Ok(inner
            .rows
            .values()
            .filter(|r| r.status == "ready" || (r.status == "unknown" && r.live_seq.is_some()))
            .max_by_key(|r| r.live_seq)
            .and_then(|r| Some((r.release.clone(), r.target.clone()?))))
    }

    async fn record(&self, rollout: &RolloutState, progress: &Progress) -> Result<(), OneError> {
        let mut inner = self.lock();
        inner
            .reports
            .push((rollout.deployment.clone(), progress.clone()));
        inner.seq += 1;
        let seq = inner.seq;
        let row = inner
            .rows
            .get_mut(&rollout.deployment)
            .expect("the rollout's row");
        // The lifecycle rule of the rows: a terminal status is sticky.
        let terminal = matches!(row.status, "ready" | "error" | "canceled" | "unknown");
        if !terminal {
            row.target.clone_from(&rollout.target);
            match progress {
                Progress::Deploying => row.status = "building",
                Progress::Running { .. } => {
                    // Delivered and not observed (spec 028 decision 29): live, never `ready`.
                    row.status = if rollout.delivered.is_some() {
                        "unknown"
                    } else {
                        "ready"
                    };
                    row.live_seq = Some(seq);
                }
                Progress::Failed(why) => {
                    row.status = "error";
                    row.message = Some(why.clone());
                }
                Progress::Canceled => row.status = "canceled",
            }
        }
        if let Progress::Running { generation } = progress
            && !terminal
        {
            inner.current = Some(rollout.release.clone());
            inner.observed_generation = inner.observed_generation.max(*generation);
        }
        Ok(())
    }
}

async fn harness(world: &Arc<World>) -> Option<ProgramHarness> {
    let h = ProgramHarness::new().await.unwrap()?;
    h.register(Rollout::new(world.clone())).unwrap();
    Some(h)
}

async fn start(h: &ProgramHarness, world: &World, release: &str, deployment: &str) -> ProgramId {
    let started = h
        .start_with::<Rollout>(
            Some(RESOURCE),
            &world.state(release, deployment),
            StartOptions::default(),
        )
        .await
        .unwrap();
    started.id
}

/// Drives until `id` has ended, one poll interval at a time; `each` runs at every pause.
async fn finish(h: &ProgramHarness, id: &ProgramId, mut each: impl FnMut()) -> Status {
    for _ in 0..400 {
        h.run_until_idle().await.unwrap();
        each();
        let status = h.status(id).await.unwrap();
        if status.is_final() {
            return status;
        }
        h.advance(POLL);
    }
    panic!("the rollout never ended: {:?}", h.get(id).await.unwrap());
}

/// A-H03-6: a crash before, during (after the effect, before the commit) and after every step;
/// the rollout still ends once, the target was changed once, and the release is live once.
#[tokio::test]
async fn a_crash_at_every_step_converges_exactly_once() {
    // The control: what an undisturbed rollout changes on its target.
    let undisturbed = {
        let world = World::new();
        let Some(h) = harness(&world).await else {
            return;
        };
        let target = World::target("control");
        world.place(&target);
        let release = world.release(1);
        let id = start(&h, &world, &release, "dpl_1").await;
        assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);
        world.fake.effects(&target).writes()
    };
    assert!(undisturbed > 0);
    for label in STEPS {
        for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
            let world = World::new();
            let Some(mut h) = harness(&world).await else {
                return;
            };
            let target = World::target("a");
            world.place(&target);
            let release = world.release(1);
            let id = start(&h, &world, &release, "dpl_1").await;
            h.crash_at(label, point);
            // Up to the crash: the wait for readiness needs the clock to move.
            for _ in 0..20 {
                h.run_until_idle().await.unwrap();
                if h.crashes().hits().contains(&(label.to_owned(), point)) {
                    break;
                }
                h.advance(POLL);
            }
            assert!(
                h.crashes().hits().contains(&(label.to_owned(), point)),
                "the crash at {label} {point:?} happened"
            );
            // A new process, after the dead one's lease.
            h = h.restart();
            let status = finish(&h, &id, || {}).await;
            let view = h.get(&id).await.unwrap();
            assert_eq!(status, Status::Succeeded, "{label} {point:?}: {view:?}");

            let effects = world.fake.effects(&target);
            assert_eq!(
                (effects.replaced, effects.deleted),
                (0, 0),
                "{label} {point:?}: nothing was replaced or removed: {effects:?}"
            );
            assert_eq!(
                effects.writes(),
                undisturbed,
                "{label} {point:?}: a crashed rollout changed the target exactly as an \
                 undisturbed one does: {effects:?}"
            );
            assert_eq!(world.serving(&target), Some(digest(1)), "{label} {point:?}");
            let row = world.row("dpl_1");
            assert_eq!(row.status, "ready", "{label} {point:?}");
            let inner = world.lock();
            assert_eq!(inner.current.as_deref(), Some(release.as_str()));
            assert_eq!(inner.observed_generation, inner.generation);
            assert_eq!(
                inner.rows.values().filter(|r| r.live_seq.is_some()).count(),
                1,
                "{label} {point:?}: it went live once"
            );
        }
    }
}

/// A-H03-10, first half: a release that arrives while a rollout runs queues behind it, never
/// interrupts it, and starts after it ends.
#[tokio::test]
async fn a_release_that_arrives_during_a_rollout_queues_behind_it() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("a");
    world.place(&target);
    world.fake.set_profile(&target, Profile::Slow);
    let (r1, r2, r3) = (world.release(1), world.release(2), world.release(3));

    let first = start(&h, &world, &r1, "dpl_1").await;
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&first).await.unwrap(), Status::Waiting);
    assert_eq!(world.row("dpl_1").status, "building");

    // Two more arrive while the first still waits for readiness.
    let second = start(&h, &world, &r2, "dpl_2").await;
    let third = start(&h, &world, &r3, "dpl_3").await;
    h.run_until_idle().await.unwrap();
    for (id, row) in [(&second, "dpl_2"), (&third, "dpl_3")] {
        let view = h.get(id).await.unwrap();
        assert_eq!(view.wait_reason, Some(WaitReason::Queued), "{view:?}");
        assert_eq!(
            world.row(row).status,
            "queued",
            "a queued rollout did nothing"
        );
    }

    assert_eq!(finish(&h, &first, || {}).await, Status::Succeeded);
    assert_eq!(world.serving(&target), Some(digest(1)));
    // From here on something always answers: each later release replaces a running one.
    let mut never_down = true;
    let w = world.clone();
    let t = target.clone();
    assert_eq!(
        finish(&h, &third, || never_down &= w.serving(&t).is_some()).await,
        Status::Succeeded
    );
    assert!(
        never_down,
        "a replace never left the process without an answer"
    );
    assert_eq!(h.status(&second).await.unwrap(), Status::Succeeded);
    let (one, two, three) = (world.row("dpl_1"), world.row("dpl_2"), world.row("dpl_3"));
    assert!(
        one.live_seq < two.live_seq && two.live_seq < three.live_seq,
        "they went live in the order they arrived: {one:?} {two:?} {three:?}"
    );
    assert_eq!(world.serving(&target), Some(digest(3)));
    assert_eq!(world.lock().current.as_deref(), Some(r3.as_str()));
}

/// A-H03-10, second half: a person's cancel ends the running rollout at its next boundary and
/// the previous release keeps serving. The cancels arrive at pseudo-random moments.
#[tokio::test]
async fn a_cancel_ends_the_rollout_and_the_previous_release_keeps_serving() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("a");
    world.place(&target);
    let live = world.release(1);
    let id = start(&h, &world, &live, "dpl_1").await;
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);
    world.fake.set_profile(&target, Profile::Slow);

    // A fixed sequence, so a red run repeats: how many poll intervals pass before the cancel.
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    for round in 0..8_u8 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let pauses = seed % 5;
        let release = world.release(10 + round);
        let deployment = format!("dpl_c{round}");
        let id = start(&h, &world, &release, &deployment).await;
        for _ in 0..pauses {
            h.run_until_idle().await.unwrap();
            assert_eq!(world.serving(&target), Some(digest(1)), "round {round}");
            h.advance(POLL);
        }
        if h.status(&id).await.unwrap().is_final() {
            // It finished before the cancel came: the next round cancels a later one. Put the
            // first release back so the invariant below stays "release 1 serves".
            let back = start(&h, &world, &live, &format!("dpl_b{round}")).await;
            assert_eq!(finish(&h, &back, || {}).await, Status::Succeeded);
            continue;
        }
        h.signal(&id, CANCEL).await.unwrap();
        let w = world.clone();
        let t = target.clone();
        let mut served = true;
        let status = finish(&h, &id, || served &= w.serving(&t) == Some(digest(1))).await;
        assert_eq!(
            status,
            Status::Canceled,
            "round {round} after {pauses} pauses"
        );
        assert!(served, "round {round}: release 1 answered all along");
        assert_eq!(world.row(&deployment).status, "canceled", "round {round}");
        assert_eq!(world.lock().current.as_deref(), Some(live.as_str()));
        // The target is back on the previous release, all of it ready.
        let adapter: &dyn WorkloadTarget = &world.fake;
        let row = TargetRow::new(target.clone(), TargetKind::Fake, "a");
        let mut converged = false;
        for _ in 0..20 {
            let observed = adapter
                .observe(&TargetCx::new(), &row, &world.subject())
                .await
                .unwrap();
            if observed.converged(&workload(1)) {
                converged = true;
                break;
            }
        }
        assert!(converged, "round {round}: the target runs release 1 again");
    }
}

/// A cancel of a first deploy removes what it started; a rollout that fails puts the previous
/// release back, and a first deploy that fails is left for a person to look at.
#[tokio::test]
async fn a_first_deploy_and_a_failure_end_where_they_should() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("a");
    world.place(&target);
    world.fake.set_profile(&target, Profile::Slow);
    let r1 = world.release(1);

    // Canceled before it was ever ready: nothing is left on the target.
    let id = start(&h, &world, &r1, "dpl_1").await;
    h.run_until_idle().await.unwrap();
    h.signal(&id, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &id, || {}).await, Status::Canceled);
    assert_eq!(world.serving(&target), None);
    assert_eq!(world.row("dpl_1").status, "canceled");
    assert_eq!(world.lock().current, None);

    // A first deploy that is not ready in time fails and stays where it is.
    let destroys = world.fake.effects(&target).destroys;
    let mut state = world.state(&r1, "dpl_2");
    state.timeout_seconds = 4;
    let id = h
        .start_with::<Rollout>(Some(RESOURCE), &state, StartOptions::default())
        .await
        .unwrap()
        .id;
    assert_eq!(finish(&h, &id, || {}).await, Status::Failed);
    let row = world.row("dpl_2");
    assert_eq!(row.status, "error");
    assert!(
        row.message
            .as_deref()
            .is_some_and(|m| m.starts_with("not ready after 4 s")),
        "{row:?}"
    );
    assert_eq!(world.lock().current, None);
    assert_eq!(
        world.fake.effects(&target).destroys,
        destroys,
        "the failed first deploy was not removed"
    );

    // With a release live, a later one that fails is taken back.
    world.fake.set_profile(&target, Profile::Normal);
    let id = start(&h, &world, &r1, "dpl_3").await;
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);
    world.fake.set_profile(&target, Profile::Slow);
    let r2 = world.release(2);
    let mut state = world.state(&r2, "dpl_4");
    state.timeout_seconds = 4;
    let id = h
        .start_with::<Rollout>(Some(RESOURCE), &state, StartOptions::default())
        .await
        .unwrap()
        .id;
    let w = world.clone();
    let t = target.clone();
    let mut served = true;
    assert_eq!(
        finish(&h, &id, || served &= w.serving(&t) == Some(digest(1))).await,
        Status::Failed
    );
    assert!(served, "release 1 answered all along");
    assert_eq!(world.row("dpl_4").status, "error");
    assert_eq!(world.lock().current.as_deref(), Some(r1.as_str()));
    let adapter: &dyn WorkloadTarget = &world.fake;
    let row = TargetRow::new(target.clone(), TargetKind::Fake, "a");
    let mut observed = adapter
        .observe(&TargetCx::new(), &row, &world.subject())
        .await
        .unwrap();
    for _ in 0..20 {
        if observed.converged(&workload(1)) {
            break;
        }
        observed = adapter
            .observe(&TargetCx::new(), &row, &world.subject())
            .await
            .unwrap();
    }
    assert!(
        observed.converged(&workload(1)),
        "the target runs release 1 again, not the release that failed"
    );
}

/// A-H03-7: a placement move creates on the new target, waits until it is ready there, and only
/// then leaves the old one. At no pause are both stopped, and a canceled move never touches the
/// target the resource runs on.
#[tokio::test]
async fn a_move_creates_before_it_destroys() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let (a, b, c) = (World::target("a"), World::target("b"), World::target("c"));
    world.place(&a);
    let release = world.release(1);
    let id = start(&h, &world, &release, "dpl_1").await;
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);
    assert_eq!(world.serving(&a), Some(digest(1)));

    // Moved to `b`: the same release rolls out there.
    world.place(&b);
    world.fake.set_profile(&b, Profile::Slow);
    let id = start(&h, &world, &release, "dpl_2").await;
    let w = world.clone();
    let (ta, tb) = (a.clone(), b.clone());
    let mut pauses = Vec::new();
    let status = finish(&h, &id, || {
        pauses.push((w.serving(&ta).is_some(), w.serving(&tb).is_some()));
    })
    .await;
    assert_eq!(status, Status::Succeeded);
    assert!(
        pauses.iter().all(|(old, new)| *old || *new),
        "at every pause one of the two answered: {pauses:?}"
    );
    assert!(
        pauses.iter().any(|(old, new)| *old && !*new),
        "the old target answered while the new one was not ready yet: {pauses:?}"
    );
    assert_eq!(world.serving(&a), None, "the old target let go");
    assert_eq!(world.serving(&b), Some(digest(1)));
    assert_eq!(world.row("dpl_2").target.as_deref(), Some(b.as_str()));
    assert_eq!(
        world.fake.effects(&a).destroys,
        1,
        "the old target was left once"
    );
    {
        let inner = world.lock();
        assert_eq!(inner.observed_generation, inner.generation);
    }

    // A move that is canceled: what it started on `c` is removed, `b` never notices.
    world.place(&c);
    world.fake.set_profile(&c, Profile::Slow);
    let before = world.fake.effects(&b);
    let id = start(&h, &world, &release, "dpl_3").await;
    h.run_until_idle().await.unwrap();
    h.signal(&id, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &id, || {}).await, Status::Canceled);
    assert_eq!(world.serving(&c), None);
    assert_eq!(world.serving(&b), Some(digest(1)));
    let after = world.fake.effects(&b);
    assert_eq!(
        (after.writes(), after.destroys, after.applies),
        (before.writes(), before.destroys, before.applies),
        "a canceled move did not touch the target the resource runs on"
    );
}

/// Decision 8: an unreachable target pauses a rollout; it is waited for, never failed.
#[tokio::test]
async fn an_unreachable_target_is_waited_for() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("a");
    world.place(&target);
    let release = world.release(1);
    world.fake.set_reachable(&target, false);
    let id = start(&h, &world, &release, "dpl_1").await;
    for _ in 0..90 {
        h.run_until_idle().await.unwrap();
        h.advance(Duration::from_secs(10));
    }
    // Fifteen minutes on, past the readiness timeout: still waiting, not failed.
    assert_eq!(h.status(&id).await.unwrap(), Status::Waiting);
    assert_eq!(world.row("dpl_1").status, "building");
    world.fake.set_reachable(&target, true);
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);
    assert_eq!(world.serving(&target), Some(digest(1)));
}

/// Spec 028 decisions 28 and 29 (A-H07-20; changed later by H07): a release handed on to a person
/// waits for the merge however long it takes (the readiness clock does not run), polls at
/// [`PROPOSAL_POLL`], and ends delivered: the release is current, its row `unknown`, never
/// `ready` on faith.
#[tokio::test]
async fn a_handed_on_release_waits_for_the_merge_and_ends_delivered() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("handed");
    world.place(&target);
    let r1 = world.release(1);
    let id = start(&h, &world, &r1, "dpl_1").await;
    // Twenty minutes with the change request open: past the readiness timeout, still waiting.
    for _ in 0..20 {
        h.run_until_idle().await.unwrap();
        h.advance(PROPOSAL_POLL);
    }
    assert_eq!(h.status(&id).await.unwrap(), Status::Waiting);
    assert_eq!(world.row("dpl_1").status, "building");
    assert_eq!(world.handed.lock().opened, 1, "one change request");
    assert_eq!(world.lock().current, None);

    world.handed.merge();
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);
    assert_eq!(world.row("dpl_1").status, "unknown", "delivered, not ready");
    assert_eq!(world.lock().current.as_deref(), Some(r1.as_str()));
    let output = h.get(&id).await.unwrap().outcome;
    assert_eq!(
        output.as_ref().and_then(|o| o["delivered"].as_str()),
        Some("merged 0a1b2c"),
        "{output:?}"
    );
    // A delivered release counts as live: the next rollout knows what ran before.
    assert_eq!(
        world.live(RESOURCE).await.unwrap(),
        Some((r1, target.clone()))
    );
}

/// Decision 28's cancel (A-H07-20): a rollout canceled, or failed, while its change request is
/// open closes it with the reason ("withdraw") and puts nothing back, since nothing reached the
/// target; the delivered release stays current. A target that acts at once (the fake) answers
/// `false` and is undone as before: the tests above are the control.
#[tokio::test]
async fn a_cancel_or_a_failure_withdraws_what_was_handed_on() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("handed");
    world.place(&target);
    let r1 = world.release(1);
    let id = start(&h, &world, &r1, "dpl_1").await;
    h.run_until_idle().await.unwrap();
    world.handed.merge();
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);

    // Canceled while its change request is open.
    let r2 = world.release(2);
    let id = start(&h, &world, &r2, "dpl_2").await;
    for _ in 0..3 {
        h.run_until_idle().await.unwrap();
        h.advance(PROPOSAL_POLL);
    }
    assert_eq!(world.handed.lock().opened, 2);
    h.signal(&id, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &id, || {}).await, Status::Canceled);
    {
        let handed = world.handed.lock();
        assert_eq!(handed.withdrawn.len(), 1, "{:?}", handed.withdrawn);
        assert!(handed.withdrawn[0].starts_with("Canceled in Ever One"));
        assert_eq!(handed.opened, 2, "nothing was put back: no revert proposed");
        assert_eq!(handed.destroys, 0);
        assert_eq!(handed.merged, Some(workload(1)));
    }
    assert_eq!(world.row("dpl_2").status, "canceled");
    assert_eq!(world.lock().current.as_deref(), Some(r1.as_str()));

    // Failed while its change request is open: withdrawn too.
    let r3 = world.release(3);
    let id = start(&h, &world, &r3, "dpl_3").await;
    h.run_until_idle().await.unwrap();
    assert_eq!(world.handed.lock().opened, 3);
    world.handed.lock().broken = true;
    let status = finish(&h, &id, || {}).await;
    world.handed.lock().broken = false;
    assert_eq!(status, Status::Failed);
    {
        let handed = world.handed.lock();
        assert_eq!(handed.withdrawn.len(), 2, "{:?}", handed.withdrawn);
        assert!(
            handed.withdrawn[1].starts_with("The rollout failed in Ever One"),
            "{:?}",
            handed.withdrawn
        );
        assert_eq!(handed.opened, 3, "nothing was put back");
        assert_eq!(handed.open, None);
    }
    assert_eq!(world.row("dpl_3").status, "error");
    assert_eq!(world.lock().current.as_deref(), Some(r1.as_str()));
}

/// Spec 026 decision 16 (H05): a target that ends a rollout itself (`rollout-failed` on a process
/// of the release) fails it at once with the target's cause and evidence, not at the timeout, and
/// the release that served before still serves. The control: the same release never ready, without
/// the condition, waits for the timeout.
#[tokio::test]
async fn a_rollout_the_target_ended_fails_at_once() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("ending");
    world.place(&target);
    let r1 = world.release(1);
    let id = start(&h, &world, &r1, "dpl_1").await;
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);

    world.fake.set_profile(&target, Profile::Slow);
    world.ending.set(true);
    let r2 = world.release(2);
    let mut state = world.state(&r2, "dpl_2");
    state.timeout_seconds = 600;
    let id = h
        .start_with::<Rollout>(Some(RESOURCE), &state, StartOptions::default())
        .await
        .unwrap()
        .id;
    let (w, t) = (world.clone(), target.clone());
    let (mut polls, mut served) = (0_u32, true);
    let status = finish(&h, &id, || {
        polls += 1;
        served &= w.serving(&t) == Some(digest(1));
    })
    .await;
    assert_eq!(status, Status::Failed);
    assert!(polls < 20, "failed at once, not after 600 s: {polls} polls");
    assert!(served, "release 1 answered all along");
    let row = world.row("dpl_2");
    assert_eq!(row.status, "error");
    assert_eq!(
        row.message.as_deref(),
        Some("`web`: crash-loop: exit 1 after 3 restarts"),
        "{row:?}"
    );
    assert_eq!(world.lock().current.as_deref(), Some(r1.as_str()));

    // The control: a release whose readiness probe never passes, nothing ended by the target:
    // the timeout decides.
    world.ending.set(false);
    world.fake.set_profile(&target, Profile::Normal);
    let mut never = workload(3);
    never.processes[0].env = serde_json::from_value(json!([{
        "name": ever_one_deploy_api::workload_target::conformance::BEHAVIOR_ENV,
        "value": ever_one_deploy_api::workload_target::conformance::PROBE_FAILS,
    }]))
    .unwrap();
    let r3 = "rel_never".to_owned();
    world.lock().releases.insert(
        r3.clone(),
        ReleaseView {
            id: r3.clone(),
            resource: RESOURCE.to_owned(),
            workload: never,
        },
    );
    let mut state = world.state(&r3, "dpl_3");
    state.timeout_seconds = 30;
    let id = h
        .start_with::<Rollout>(Some(RESOURCE), &state, StartOptions::default())
        .await
        .unwrap()
        .id;
    let mut polls = 0_u32;
    assert_eq!(finish(&h, &id, || polls += 1).await, Status::Failed);
    assert!(polls >= 10, "waited for its timeout: {polls} polls");
    let row = world.row("dpl_3");
    assert!(
        row.message
            .as_deref()
            .is_some_and(|m| m.starts_with("not ready after 30 s")),
        "{row:?}"
    );
}

/// Drives a rollout to its end, observing the target at every pause. Returns how it ended,
/// whether a pause saw `api` moved off `api_before` (`None`: not there) while `migrate` was not
/// ready on `release`, and whether a pause saw `migrate` on `release` while `api` had not moved.
async fn drive_watching(
    h: &ProgramHarness,
    world: &World,
    target: &str,
    id: &ProgramId,
    api_before: Option<&String>,
    release: &Workload,
) -> (Status, bool, bool) {
    let new = release.process_hashes();
    let row = TargetRow::new(target.to_owned(), TargetKind::Fake, "a");
    let (mut early, mut alone) = (false, false);
    for _ in 0..400 {
        h.run_until_idle().await.unwrap();
        let observed = world
            .fake
            .observe(&TargetCx::new(), &row, &world.subject())
            .await
            .unwrap();
        let hash = |name: &str| observed.process(name).and_then(|p| p.spec_hash.clone());
        let api_moved = hash("api").as_ref() != api_before;
        let gate_ready = observed
            .process("migrate")
            .is_some_and(|p| p.spec_hash.as_ref() == new.get("migrate") && p.is_ready());
        early |= api_moved && !gate_ready;
        alone |= hash("migrate").as_ref() == new.get("migrate") && !api_moved;
        let status = h.status(id).await.unwrap();
        if status.is_final() {
            return (status, early, alone);
        }
        h.advance(POLL);
    }
    panic!("the rollout never ended: {:?}", h.get(id).await.unwrap());
}

/// A rollout whose policy names a gate process moves that process first, on a first deploy and on a
/// later one; the others keep what they ran until the gate is ready on the release, then follow.
/// The control: without a gate both move at once.
#[tokio::test]
async fn a_gate_process_rolls_out_before_the_rest() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("a");
    world.place(&target);
    world.fake.set_profile(&target, Profile::Slow);
    let gated = |release: &str, deployment: &str| {
        let mut state = world.state(release, deployment);
        state.gate = Some("migrate".to_owned());
        state
    };

    // A first deploy: the gate alone, then `api`.
    let r1 = world.release_of("rel_s1", stack(1, 1));
    let id = h
        .start_with::<Rollout>(
            Some(RESOURCE),
            &gated(&r1, "dpl_1"),
            StartOptions::default(),
        )
        .await
        .unwrap()
        .id;
    let (status, early, alone) = drive_watching(&h, &world, &target, &id, None, &stack(1, 1)).await;
    assert_eq!(status, Status::Succeeded, "{:?}", h.get(&id).await.unwrap());
    assert!(!early, "`api` started before the gate was ready");
    assert!(alone, "the gate ran alone first");

    // A later deploy: `api` keeps release 1 until the gate is ready on release 2.
    let before = stack(1, 1).process_hashes();
    let r2 = world.release_of("rel_s2", stack(2, 2));
    let id = h
        .start_with::<Rollout>(
            Some(RESOURCE),
            &gated(&r2, "dpl_2"),
            StartOptions::default(),
        )
        .await
        .unwrap()
        .id;
    let (status, early, alone) =
        drive_watching(&h, &world, &target, &id, before.get("api"), &stack(2, 2)).await;
    assert_eq!(status, Status::Succeeded, "{:?}", h.get(&id).await.unwrap());
    assert!(!early, "`api` moved before the gate was ready");
    assert!(alone, "the gate moved alone first");
    let subject = world.subject();
    for process in ["migrate", "api"] {
        assert_eq!(
            world.fake.serving(&target, &subject, process),
            Some(digest(2)),
            "{process}"
        );
    }
    assert_eq!(world.row("dpl_2").status, "ready");
    assert_eq!(world.lock().current.as_deref(), Some(r2.as_str()));

    // The control: no gate, both move together.
    let before = stack(2, 2).process_hashes();
    let r3 = world.release_of("rel_s3", stack(3, 3));
    let id = start(&h, &world, &r3, "dpl_3").await;
    let (status, early, _) =
        drive_watching(&h, &world, &target, &id, before.get("api"), &stack(3, 3)).await;
    assert_eq!(status, Status::Succeeded);
    assert!(early, "without a gate `api` moves with it");
}

/// A gate that fails fails the rollout before any other process moved, and the release before comes
/// back.
#[tokio::test]
async fn a_gate_that_fails_fails_the_rollout_before_the_rest_moves() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let target = World::target("ending");
    world.place(&target);
    let r1 = world.release_of("rel_s1", stack(1, 1));
    let id = start(&h, &world, &r1, "dpl_1").await;
    assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);

    world.fake.set_profile(&target, Profile::Slow);
    world.ending.set(true);
    let r2 = world.release_of("rel_s2", stack(2, 2));
    let mut state = world.state(&r2, "dpl_2");
    state.gate = Some("migrate".to_owned());
    let id = h
        .start_with::<Rollout>(Some(RESOURCE), &state, StartOptions::default())
        .await
        .unwrap()
        .id;
    let (w, t, subject) = (world.clone(), target.clone(), world.subject());
    let mut api_kept = true;
    let status = finish(&h, &id, || {
        api_kept &= w.fake.serving(&t, &subject, "api") == Some(digest(1));
    })
    .await;
    assert_eq!(status, Status::Failed);
    assert!(api_kept, "`api` answered on release 1 all along");
    let row = world.row("dpl_2");
    assert_eq!(row.status, "error");
    assert_eq!(
        row.message.as_deref(),
        Some("the gate process failed: `migrate`: crash-loop: exit 1 after 3 restarts"),
        "{row:?}"
    );
    assert_eq!(world.lock().current.as_deref(), Some(r1.as_str()));
    assert_eq!(
        world.fake.effects(&target).replaced,
        2,
        "only `migrate` was replaced: to release 2, then back to release 1"
    );
}

/// A-H03-6: a crash around either gated step (the first wave's `apply` and its wait) still ends
/// with the release live once and the target changed as an undisturbed gated rollout changes it.
#[tokio::test]
async fn a_crash_in_the_gate_wave_converges_exactly_once() {
    let gated_deploy = |world: &Arc<World>, target: &str| {
        world.place(target);
        let release = world.release_of("rel_s1", stack(1, 1));
        let mut state = world.state(&release, "dpl_1");
        state.gate = Some("migrate".to_owned());
        state
    };
    let undisturbed = {
        let world = World::new();
        let Some(h) = harness(&world).await else {
            return;
        };
        let target = World::target("control");
        let state = gated_deploy(&world, &target);
        let id = h
            .start_with::<Rollout>(Some(RESOURCE), &state, StartOptions::default())
            .await
            .unwrap()
            .id;
        assert_eq!(finish(&h, &id, || {}).await, Status::Succeeded);
        world.fake.effects(&target).writes()
    };
    for label in ["apply", "wait_ready"] {
        for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
            let world = World::new();
            let Some(mut h) = harness(&world).await else {
                return;
            };
            let target = World::target("a");
            let state = gated_deploy(&world, &target);
            let id = h
                .start_with::<Rollout>(Some(RESOURCE), &state, StartOptions::default())
                .await
                .unwrap()
                .id;
            h.crash_at(label, point);
            for _ in 0..20 {
                h.run_until_idle().await.unwrap();
                if h.crashes().hits().contains(&(label.to_owned(), point)) {
                    break;
                }
                h.advance(POLL);
            }
            h = h.restart();
            let status = finish(&h, &id, || {}).await;
            assert_eq!(status, Status::Succeeded, "{label} {point:?}");
            assert_eq!(
                world.fake.effects(&target).writes(),
                undisturbed,
                "{label} {point:?}"
            );
            let subject = world.subject();
            for process in ["migrate", "api"] {
                assert_eq!(
                    world.fake.serving(&target, &subject, process),
                    Some(digest(1)),
                    "{label} {point:?} {process}"
                );
            }
            assert_eq!(world.row("dpl_1").status, "ready", "{label} {point:?}");
        }
    }
}
