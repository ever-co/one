use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde_json::{Value, json};

use super::{
    AgentRole, Applied, Capabilities, ExecInput, ExecOutput, ExecRequest, ExecSession,
    ExportArtifacts, HttpRequest, IdempotencyKey, LogLine, LogOutput, LogQuery, LogStream,
    MetricSeries, MetricsQuery, Observed, Plan, PlanAction, ProcessObserved, ProcessState,
    RunHandle, RunRequest, Subject, TargetCx, TargetDirectory, TargetDraft, TargetError,
    TargetHealth, TargetKind, TargetRow, WorkloadTarget, WorkloadTargets, template_hash,
};
use crate::workload::Workload;

const V1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const V2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn workload(digest: &str, replicas: u32) -> Workload {
    serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": digest },
            "ports": [{ "name": "http", "port": 8080, "expose": "public" }],
            "replicas": replicas,
        }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    }))
    .unwrap()
}

fn subject() -> Subject {
    Subject::new(WorkspaceId::new(), "prj_1", "env_1", "res_1")
}

/// The workload's routes, as a target that holds them reports them.
fn held_routes(workload: &Workload) -> Vec<super::PartObserved> {
    workload
        .routes
        .iter()
        .map(|r| super::PartObserved {
            name: r.name.clone(),
            hash: Some(crate::workload::sha256(&crate::workload::canonical_json(
                &serde_json::to_value(r).unwrap(),
            ))),
        })
        .collect()
}

/// What a target running `workload`'s processes in full reports (its routes are not held yet).
fn running(subject: &Subject, workload: &Workload) -> Observed {
    let hashes = workload.process_hashes();
    Observed {
        subject: subject.clone(),
        processes: workload
            .processes
            .iter()
            .map(|p| ProcessObserved {
                name: p.name.clone(),
                spec_hash: hashes.get(&p.name).cloned(),
                template_hash: Some(template_hash(p)),
                desired_replicas: p.replicas,
                ready_replicas: p.replicas,
                previous: None,
                image_digest: Some(p.image.digest.clone()),
                restarts: 0,
                last_exit: None,
                state: ProcessState::Running,
                conditions: Vec::new(),
            })
            .collect(),
        routes: Vec::new(),
        volumes: Vec::new(),
    }
}

#[test]
fn kinds_and_health_round_trip_through_their_wire_names() {
    for kind in TargetKind::ALL {
        assert_eq!(TargetKind::parse(kind.as_str()), Some(kind));
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(kind.as_str()));
    }
    assert_eq!(TargetKind::parse("cluster"), None);
    for health in ["unknown", "healthy", "degraded", "unreachable"] {
        assert_eq!(TargetHealth::parse(health).unwrap().as_str(), health);
    }
    assert_eq!(TargetHealth::parse("fine"), None);
}

#[test]
fn the_capability_set_is_closed() {
    // Control: a document of known keys parses.
    let known = json!({ "arch": ["x86_64"], "protocols": { "tcp": true }, "exec": true });
    let caps = Capabilities::parse(&known).unwrap();
    assert!(caps.exec && caps.protocols.tcp && !caps.protocols.udp);
    // An unknown key is refused, at the top and inside a nested object.
    assert!(Capabilities::parse(&json!({ "teleport": true })).is_err());
    assert!(Capabilities::parse(&json!({ "protocols": { "sctp": true } })).is_err());
    assert!(Capabilities::parse(&json!({ "build": { "engine": "x", "turbo": true } })).is_err());

    let schema = Capabilities::json_schema();
    assert_eq!(schema["additionalProperties"], json!(false), "{schema}");
    let properties = schema["properties"].as_object().unwrap();
    for key in [
        // decision 7
        "arch",
        "protocols",
        "public_ingress",
        "volumes",
        "gpu",
        "privileged_allowed",
        "max_replicas",
        "exec",
        "logs",
        "metrics",
        "jobs",
        "sandboxed_runtime",
        "kubernetes_version",
        "regions",
        // decision 7a
        "build",
        "jobs_scheduled",
        "jobs_one_off",
        "jobs_exec_mode",
        "jobs_host_tasks",
        "volume_drivers",
        "volume_io_limits",
        "volume_encryption",
        "bind_mounts",
        "route_api",
        "route_features",
        "edge_modules",
        "storage_classes",
        "rwx_classes",
        "volume_snapshots",
        "volume_expansion",
        "autoscaling",
        "operators",
        "network_policy_enforced",
        "load_balancer",
        "dual_stack",
        "raw_manifests",
        "release_commands",
        "cni_encryption",
        "isolation_levels",
        "user_namespaces",
        "mac",
    ] {
        assert!(properties.contains_key(key), "the schema lists `{key}`");
    }
    assert_eq!(properties.len(), 41, "a new key is added to this test too");
}

#[test]
fn keys_of_later_specs_are_absent_until_reported() {
    // An adapter that reports only the base set serialises only the base set: nothing a later
    // spec added shows up, so it never reads as true.
    let base = Capabilities {
        arch: vec!["x86_64".into()],
        exec: true,
        ..Capabilities::default()
    };
    let doc = base.to_value();
    let keys: Vec<&str> = doc
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "arch",
            "exec",
            "gpu",
            "jobs",
            "logs",
            "metrics",
            "privileged_allowed",
            "protocols",
            "public_ingress",
            "regions",
            "sandboxed_runtime",
            "volumes",
        ]
    );
    assert_eq!(Capabilities::parse(&doc).unwrap(), base);
    // Control: a reported key does serialise and survives the round trip.
    let reporting = Capabilities {
        autoscaling: true,
        route_api: Some("gateway".into()),
        ..base
    };
    let doc = reporting.to_value();
    assert_eq!(doc["autoscaling"], json!(true));
    assert_eq!(doc["route_api"], json!("gateway"));
    assert_eq!(Capabilities::parse(&doc).unwrap(), reporting);
    // An empty document is a target that can do nothing.
    let nothing = Capabilities::parse(&json!({})).unwrap();
    assert!(!nothing.exec && !nothing.autoscaling && !nothing.runs_arch("x86_64"));
}

#[test]
fn a_plan_compares_processes_by_hash() {
    let subject = subject();
    let v1 = workload(V1, 1);

    // Nothing runs: everything is created.
    let plan = Plan::diff(&v1, &Observed::absent(subject.clone()));
    assert_eq!(plan.process("web").unwrap().action, PlanAction::Create);
    assert_eq!(plan.routes[0].action, PlanAction::Create);
    assert!(!plan.is_noop() && !plan.is_disruptive());
    assert_eq!(plan.desired_hash, v1.hash());
    assert_eq!(plan.subject, subject);

    // The same workload runs: nothing to do (the control for every case below).
    let mut now = running(&subject, &v1);
    let noop = Plan::diff(&v1, &now);
    assert_eq!(noop.process("web").unwrap().action, PlanAction::Noop);

    // Only the replica count differs: in place, no restart.
    let scaled = Plan::diff(&workload(V1, 3), &now);
    let line = scaled.process("web").unwrap();
    assert_eq!(line.action, PlanAction::UpdateInPlace);
    assert_eq!(line.reasons, ["replicas 1 → 3"]);
    assert!(!scaled.is_disruptive());

    // Another image: replaced, and the plan warns about the restart.
    let updated = Plan::diff(&workload(V2, 1), &now);
    assert_eq!(updated.process("web").unwrap().action, PlanAction::Replace);
    assert!(updated.is_disruptive());
    assert_eq!(updated.warnings, ["this will restart 1 process(es)"]);

    // A process the workload no longer names is deleted.
    now.processes.push(ProcessObserved {
        name: "worker".into(),
        ..now.processes[0].clone()
    });
    let pruned = Plan::diff(&v1, &now);
    assert_eq!(pruned.process("worker").unwrap().action, PlanAction::Delete);
    assert_eq!(pruned.process("web").unwrap().action, PlanAction::Noop);
    assert!(pruned.is_disruptive());
    assert_eq!(
        pruned.summary(),
        "1 to create, 0 to update in place, 0 to replace, 1 to delete, 1 unchanged"
    );
}

#[test]
fn stored_capabilities_survive_a_key_this_release_does_not_know() {
    // A newer release stored a key (and a nested one) this one has never heard of.
    let stored = json!({
        "arch": ["arm64"],
        "exec": true,
        "teleport": true,
        "protocols": { "tcp": true, "sctp": true },
        "build": { "engine": "x", "turbo": true },
    });
    // Input stays strict (the control): the same document is refused.
    assert!(Capabilities::parse(&stored).is_err());
    // Stored documents drop what they do not know, so it reads as absent.
    let read = Capabilities::parse_stored(&stored);
    assert!(read.exec && read.protocols.tcp && read.runs_arch("arm64"));
    assert_eq!(read.build.as_ref().unwrap().engine, "x");
    assert!(read.to_value().get("teleport").is_none());
    // A document that is no object at all is a target that can do nothing.
    assert_eq!(
        Capabilities::parse_stored(&json!("garbage")),
        Capabilities::default()
    );
    // A whole row reads the same way.
    let row: TargetRow = serde_json::from_value(json!({
        "id": "tgt_1", "workspace": null, "kind": "node", "name": "n1",
        "capabilities": stored, "health": "splendid",
    }))
    .unwrap();
    assert!(row.capabilities.exec);
    assert_eq!(
        row.health,
        TargetHealth::Unknown,
        "an unknown health reads as unknown"
    );
    assert_eq!(Capabilities::keys().len(), 41);
}

#[test]
fn values_a_newer_agent_reports_read_as_unknown() {
    let observed: ProcessObserved = serde_json::from_value(json!({
        "name": "web", "desired_replicas": 1, "ready_replicas": 0, "state": "hibernating",
    }))
    .unwrap();
    assert_eq!(observed.state, ProcessState::Unknown);
    // Control: a known state reads as itself.
    let observed: ProcessObserved = serde_json::from_value(json!({
        "name": "web", "desired_replicas": 1, "ready_replicas": 1, "state": "not-ready",
    }))
    .unwrap();
    assert_eq!(observed.state, ProcessState::NotReady);
}

#[test]
fn a_plan_knows_the_observation_it_was_made_from() {
    let subject = subject();
    let v1 = workload(V1, 1);
    let before = Observed::absent(subject.clone());
    let plan = Plan::diff(&v1, &before);
    assert!(plan.is_based_on(&before));
    let mut after = running(&subject, &v1);
    assert!(!plan.is_based_on(&after), "the target changed since");
    // Readiness and restarts are not part of what a plan depends on.
    let fingerprint = after.fingerprint();
    after.processes[0].ready_replicas = 0;
    after.processes[0].restarts = 7;
    after.processes[0].state = ProcessState::Starting;
    assert_eq!(after.fingerprint(), fingerprint);
    after.processes[0].desired_replicas = 2;
    assert_ne!(after.fingerprint(), fingerprint);
}

#[test]
fn converged_also_means_every_route_and_volume_is_held() {
    let subject = subject();
    let v1 = workload(V1, 1);
    let mut now = running(&subject, &v1);
    assert!(
        !now.converged(&v1),
        "the processes run but the route is not held yet"
    );
    let route = Plan::diff(&v1, &now);
    assert_eq!(route.routes[0].action, PlanAction::Create);
    // The target holds the route as defined: converged (the control).
    let held = serde_json::to_value(&v1.routes[0]).unwrap();
    now.routes.push(super::PartObserved {
        name: "web".into(),
        hash: Some(crate::workload::sha256(&crate::workload::canonical_json(
            &held,
        ))),
    });
    assert!(now.converged(&v1));
    assert!(Plan::diff(&v1, &now).is_noop());
    // A route the workload does not name is left over: not converged.
    now.routes.push(super::PartObserved {
        name: "old".into(),
        hash: None,
    });
    assert!(!now.converged(&v1));
    // While a replace is in progress, what still serves is the previous definition.
    let mut rolling = running(&subject, &workload(V2, 1));
    rolling.processes[0].ready_replicas = 0;
    rolling.processes[0].state = ProcessState::Starting;
    assert!(!rolling.processes[0].is_serving());
    rolling.processes[0].previous = Some(super::PreviousDefinition {
        spec_hash: None,
        image_digest: Some(V1.into()),
        ready_replicas: 1,
    });
    assert!(rolling.processes[0].is_serving() && !rolling.processes[0].is_ready());
}

#[test]
fn a_plan_is_data() {
    let plan = Plan::diff(&workload(V1, 2), &Observed::absent(subject()));
    let text = serde_json::to_string(&plan).unwrap();
    assert_eq!(serde_json::from_str::<Plan>(&text).unwrap(), plan);
    assert!(text.contains(r#""action":"create""#), "{text}");
}

/// Spec 028 decisions 28 and 29: a release handed on (a change request) is `proposed` while it
/// waits for a person and `delivered` once merged with nothing observing it; neither is
/// `converged`, and a target that sees the processes (any state but `unknown`) is never
/// `delivered`.
#[test]
fn delivered_and_proposed_are_conditions_on_every_process_of_the_release() {
    let subject = subject();
    let v1 = workload(V1, 2);
    let mark = |observed: &mut Observed, kind: &str, state: ProcessState| {
        for p in &mut observed.processes {
            p.state = state;
            p.ready_replicas = 0;
            p.conditions = vec![super::Condition {
                kind: kind.to_owned(),
                status: true,
                reason: None,
                message: Some("merged abc123".to_owned()),
            }];
        }
    };
    // The control: a target that runs it says nothing of either.
    let plain = running(&subject, &v1);
    assert_eq!((plain.delivered(&v1), plain.proposed(&v1)), (None, None));

    let mut merged = running(&subject, &v1);
    mark(&mut merged, super::DELIVERED, ProcessState::Unknown);
    assert_eq!(merged.delivered(&v1).as_deref(), Some("merged abc123"));
    assert!(!merged.converged(&v1), "never running on faith");
    assert_eq!(merged.delivered(&workload(V2, 2)), None, "another release");

    let mut seen = merged.clone();
    seen.processes[0].state = ProcessState::Pending;
    assert_eq!(
        seen.delivered(&v1),
        None,
        "an observer sees it: not delivered-unknown"
    );

    let mut open = running(&subject, &v1);
    mark(&mut open, super::PROPOSED, ProcessState::Pending);
    assert!(open.proposed(&v1).is_some());
    assert_eq!(
        open.proposed(&workload(V2, 2)),
        None,
        "another release's proposal"
    );
    assert_eq!(open.delivered(&v1), None);
    assert_eq!(Observed::absent(subject).proposed(&v1), None);
}

/// Spec 026 decision 16 (H05): a target that ended a rollout itself puts `rollout-failed` on a
/// process of the release; any one such process fails it, with the target's cause and evidence. The
/// condition on an earlier definition, or cleared, says nothing.
#[test]
fn a_rollout_the_target_ended_is_failed_by_any_process() {
    let subject = subject();
    let v2 = workload(V2, 2);
    let mut ended = running(&subject, &v2);
    // The control: running, nothing failed.
    assert_eq!(ended.failed(&v2), None);
    ended.processes[0].state = ProcessState::Degraded;
    ended.processes[0].conditions.push(super::Condition {
        kind: super::ROLLOUT_FAILED.to_owned(),
        status: true,
        reason: Some("crash-loop".to_owned()),
        message: Some("exit 1 after 3 restarts".to_owned()),
    });
    assert_eq!(
        ended.failed(&v2).as_deref(),
        Some("`web`: crash-loop: exit 1 after 3 restarts")
    );
    assert_eq!(ended.failed(&workload(V1, 2)), None, "another release");
    ended.processes[0].conditions.last_mut().unwrap().status = false;
    assert_eq!(ended.failed(&v2), None, "cleared");
}

#[test]
fn converged_means_the_same_definition_and_every_replica_ready() {
    let subject = subject();
    let v1 = workload(V1, 2);
    let mut now = running(&subject, &v1);
    now.routes = held_routes(&v1);
    assert!(now.converged(&v1), "the control: all of it runs");

    assert!(!now.converged(&workload(V2, 2)), "another image is wanted");
    assert!(!now.converged(&workload(V1, 3)), "more replicas are wanted");
    assert!(!Observed::absent(subject).converged(&v1), "nothing runs");

    now.processes[0].ready_replicas = 1;
    assert!(!now.converged(&v1), "one replica is not ready");
    now.processes[0].ready_replicas = 2;
    now.processes[0].state = ProcessState::NotReady;
    assert!(!now.converged(&v1), "the probe fails");
    now.processes[0].state = ProcessState::Running;
    now.processes.push(ProcessObserved {
        name: "old".into(),
        ..now.processes[0].clone()
    });
    assert!(
        !now.converged(&v1),
        "a process that should be gone still runs"
    );
}

#[test]
fn idempotency_keys_are_printable_and_bounded() {
    assert_eq!(
        IdempotencyKey::new("prg_01J:apply:3").unwrap().as_str(),
        "prg_01J:apply:3"
    );
    assert!(IdempotencyKey::new("").is_none());
    assert!(IdempotencyKey::new("two words").is_none());
    assert!(IdempotencyKey::new("line\nbreak").is_none());
    assert!(IdempotencyKey::new("k".repeat(IdempotencyKey::MAX_LEN)).is_some());
    assert!(IdempotencyKey::new("k".repeat(IdempotencyKey::MAX_LEN + 1)).is_none());
    // Any text gives a key, and the same text the same one.
    assert_eq!(
        IdempotencyKey::derived("prg_1:apply:3").as_str(),
        "prg_1:apply:3"
    );
    let hashed = IdempotencyKey::derived("two words");
    assert_eq!(hashed, IdempotencyKey::derived("two words"));
    assert_ne!(hashed, IdempotencyKey::derived("two  words"));
    assert!(IdempotencyKey::new(hashed.as_str()).is_some());
    // A key read from JSON is checked like any other.
    assert_eq!(
        serde_json::from_value::<IdempotencyKey>(json!("prg_1:apply:3"))
            .unwrap()
            .as_str(),
        "prg_1:apply:3"
    );
    assert!(serde_json::from_value::<IdempotencyKey>(json!("two words")).is_err());
    assert_eq!(
        serde_json::to_value(&hashed).unwrap(),
        json!(hashed.as_str())
    );
}

#[test]
fn errors_say_what_the_caller_does_next() {
    assert!(TargetError::Transient("x".into()).may_pass());
    assert!(TargetError::Unreachable("x".into()).may_pass());
    for permanent in [
        TargetError::Capacity("x".into()),
        TargetError::Invalid("x".into()),
        TargetError::unsupported("exec"),
    ] {
        assert!(!permanent.may_pass(), "{permanent}");
    }
    assert_eq!(TargetError::unsupported("exec").code(), "unsupported");
    assert!(matches!(
        OneError::from(TargetError::Unreachable("agent offline".into())),
        OneError::Upstream { .. }
    ));
    assert!(matches!(
        OneError::from(TargetError::Invalid("bad".into())),
        OneError::Invalid(_)
    ));
}

/// An adapter written against the base set only: it implements none of the verbs later specs
/// add, and reports none of their capability keys (A-H03-12). That it compiles is half the test.
struct BaseOnly;

#[async_trait]
impl WorkloadTarget for BaseOnly {
    fn kind(&self) -> TargetKind {
        TargetKind::Fake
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
        _plan: &Plan,
        _key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        Ok(Applied::default())
    }

    async fn observe(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        Ok(Observed::absent(subject.clone()))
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
}

#[tokio::test]
async fn verbs_of_later_specs_default_to_unsupported() {
    let adapter = BaseOnly;
    let cx = TargetCx::new();
    let target = TargetRow::new("tgt_1", TargetKind::Fake, "fake");
    let subject = subject();
    let key = || IdempotencyKey::new("k").unwrap();
    let run = RunHandle {
        run_key: "k".into(),
        target_ref: None,
    };

    // A target that acts at once holds nothing back: the rollout undoes as it always did.
    assert!(
        !adapter
            .withdraw(&cx, &target, &subject, "canceled")
            .await
            .unwrap()
    );
    let unsupported = |e: TargetError| matches!(e, TargetError::Unsupported(_));
    assert!(unsupported(
        adapter
            .run(
                &cx,
                &target,
                &subject,
                RunRequest::new(vec!["true".into()]),
                key()
            )
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        adapter
            .run_status(&cx, &target, &subject, &run)
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        adapter
            .run_cancel(&cx, &target, &subject, &run, key())
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        adapter
            .suspend_jobs(&cx, &target, &subject, &["report".to_owned()])
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        adapter
            .server_task(&cx, &target, super::ServerTask::EnginePrune, key())
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        adapter
            .run_attach(&cx, &target, &subject, &run, ExecRequest::default())
            .await
            .unwrap_err()
    ));
    assert!(unsupported(
        adapter
            .http_call(
                &cx,
                &target,
                &subject,
                "web",
                "http",
                HttpRequest::default()
            )
            .await
            .unwrap_err()
    ));
    // Control: a base verb the adapter does implement answers.
    assert!(
        adapter
            .observe(&cx, &target, &subject)
            .await
            .unwrap()
            .is_absent()
    );
    // Its capabilities claim none of the later keys.
    let caps = adapter.capabilities(&target);
    assert!(!caps.jobs && !caps.jobs_one_off && caps.build.is_none() && caps.route_api.is_none());
}

#[test]
fn the_registry_holds_one_adapter_per_kind() {
    let targets = WorkloadTargets::new();
    assert!(targets.get(TargetKind::Fake).is_none());
    assert!(matches!(
        targets.require(TargetKind::Node),
        Err(OneError::NotConfigured(_))
    ));
    targets.register(std::sync::Arc::new(BaseOnly));
    targets.register(std::sync::Arc::new(BaseOnly));
    assert_eq!(targets.kinds(), [TargetKind::Fake]);
    assert!(targets.require(TargetKind::Fake).is_ok());
}

#[tokio::test]
async fn an_empty_target_directory_refuses_and_links_nothing() {
    let directory = TargetDirectory::new();
    assert!(!directory.is_installed());
    let draft = TargetDraft::new(None, TargetKind::Kubernetes, "cluster");
    assert!(matches!(
        directory.create(draft).await,
        Err(OneError::NotConfigured(_))
    ));
    assert!(matches!(
        directory
            .issue_agent_enrollment("tgt_1", AgentRole::Cluster)
            .await,
        Err(OneError::NotConfigured(_))
    ));
    assert!(directory.link("tgt_1").await.unwrap().is_none());
    assert!(directory.resolve("tgt_1").await.unwrap().is_none());
    assert_eq!(
        directory.list(WorkspaceId::new(), None).await.unwrap(),
        [] as [crate::workload_target::directory::ListedTarget; 0]
    );
    assert!(matches!(
        directory.remove("tgt_1").await,
        Err(OneError::NotConfigured(_))
    ));
    assert_eq!(
        format!("{:?}", super::SingleUseToken::new("secret-token")),
        "SingleUseToken(…)"
    );
}

/// A registry and a channel written before listing and `call_for` existed.
struct Older;

#[async_trait]
impl super::TargetRegistrar for Older {
    async fn create(&self, _draft: TargetDraft) -> Result<String, OneError> {
        Ok("tgt_1".into())
    }
    async fn remove(&self, _target: &str) -> Result<(), OneError> {
        Ok(())
    }
    async fn issue_agent_enrollment(
        &self,
        _target: &str,
        _role: AgentRole,
    ) -> Result<super::SingleUseToken, OneError> {
        Ok(super::SingleUseToken::new("t"))
    }
    async fn link(&self, _target: &str) -> Result<Option<super::AgentLink>, OneError> {
        Ok(Some(std::sync::Arc::new(Older)))
    }
}

#[async_trait]
impl super::AgentChannel for Older {
    fn connected(&self) -> bool {
        true
    }
    async fn call(
        &self,
        command: &str,
        payload: Value,
        _key: IdempotencyKey,
    ) -> Result<Value, TargetError> {
        match command {
            "down" => Err(TargetError::Unreachable("node".into())),
            _ => Ok(json!({ "command": command, "payload": payload })),
        }
    }
}

#[tokio::test]
async fn an_older_registry_lists_nothing_and_an_older_channel_calls_plainly() {
    let directory = TargetDirectory::new();
    directory.install(std::sync::Arc::new(Older)).unwrap();
    assert!(
        directory
            .list(WorkspaceId::new(), Some(TargetKind::Node))
            .await
            .unwrap()
            .is_empty(),
        "a registry that cannot list answers none"
    );
    let link = directory.link("tgt_1").await.unwrap().unwrap();
    let cx = super::CallContext::new()
        .with_principal("acc_1")
        .with_plan("pln_1")
        .with_timeout(std::time::Duration::from_secs(5));
    assert_eq!(
        (cx.principal.as_deref(), cx.plan.as_deref()),
        (Some("acc_1"), Some("pln_1"))
    );
    let key = IdempotencyKey::derived("k");
    assert_eq!(
        link.call_for("status", json!({ "x": 1 }), key.clone(), &cx)
            .await
            .unwrap(),
        json!({ "command": "status", "payload": { "x": 1 } }),
        "the default sends a plain call"
    );
    assert_eq!(
        link.call_for("down", Value::Null, key, &cx).await,
        Err(super::AgentCallError::Target(TargetError::Unreachable(
            "node".into()
        ))),
        "the link's error stays the target's"
    );
}

fn line(n: u32) -> LogLine {
    LogLine {
        cursor: n.to_string(),
        process: "web".into(),
        replica: 0,
        output: LogOutput::Stdout,
        time_unix_ms: i64::from(n),
        message: format!("line {n}"),
    }
}

#[tokio::test]
async fn a_log_stream_is_bounded_and_ends() {
    let stream = LogStream::from_lines((0..3).map(line).collect());
    let lines = stream.collect().await.unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2].message, "line 2");

    // The channel holds CAPACITY lines and no more: the writer waits for the reader.
    let (tx, mut stream) = LogStream::channel();
    for n in 0..LogStream::CAPACITY {
        tx.try_send(Ok(line(u32::try_from(n).unwrap()))).unwrap();
    }
    assert!(tx.try_send(Ok(line(9999))).is_err(), "the stream is full");
    assert_eq!(stream.next().await.unwrap().unwrap().cursor, "0");
    assert!(tx.try_send(Ok(line(9999))).is_ok(), "the reader made room");

    // An error ends a collect.
    let (tx, stream) = LogStream::channel();
    tx.try_send(Ok(line(1))).unwrap();
    tx.try_send(Err(TargetError::Unreachable("agent offline".into())))
        .unwrap();
    drop(tx);
    assert!(matches!(
        stream.collect().await,
        Err(TargetError::Unreachable(_))
    ));

    assert_eq!(
        LogQuery::default().effective_limit(),
        LogQuery::DEFAULT_LIMIT
    );
    let greedy = LogQuery {
        limit: Some(u32::MAX),
        ..LogQuery::default()
    };
    assert_eq!(greedy.effective_limit(), LogQuery::MAX_LIMIT);
}

#[tokio::test]
async fn an_exec_session_is_ordered_both_ways() {
    let (mut session, mut peer) = ExecSession::pair();
    session
        .send(ExecInput::Stdin(b"ping".to_vec()))
        .await
        .unwrap();
    session.send(ExecInput::Close).await.unwrap();
    assert_eq!(
        peer.input.recv().await,
        Some(ExecInput::Stdin(b"ping".to_vec()))
    );
    assert_eq!(peer.input.recv().await, Some(ExecInput::Close));
    peer.output
        .send(ExecOutput::Stdout(b"pong".to_vec()))
        .await
        .unwrap();
    peer.output.send(ExecOutput::Exit(0)).await.unwrap();
    drop(peer);
    assert_eq!(
        session.next().await,
        Some(ExecOutput::Stdout(b"pong".to_vec()))
    );
    assert_eq!(session.next().await, Some(ExecOutput::Exit(0)));
    assert_eq!(session.next().await, None);
    assert!(matches!(
        session.send(ExecInput::Close).await,
        Err(TargetError::Transient(_))
    ));
}

#[test]
fn an_exported_workload_reads_back() {
    let v1 = workload(V1, 2);
    let export = ExportArtifacts {
        artifacts: vec![ExportArtifacts::workload_artifact(&v1)],
    };
    assert_eq!(export.workload().unwrap().hash(), v1.hash());
    assert!(ExportArtifacts::default().workload().is_none());
    let _: Value = serde_json::to_value(&export).unwrap();
}

#[test]
fn requirements_are_read_off_the_workload() {
    use super::Requirements;

    // The fixture workload: one process with a public HTTP port, and a route.
    let needs = Requirements::of(&workload(V1, 3));
    assert_eq!(
        needs,
        Requirements {
            tcp: true,
            udp: false,
            http: true,
            public_ingress: true,
            volumes: false,
            replicas: 3,
            autoscaling: false,
            gpu: false,
            privileged: false,
            operator: false,
        }
    );
    // A worker needs nothing of the network.
    let worker: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "worker",
            "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": V1 },
        }],
    }))
    .unwrap();
    assert_eq!(
        Requirements::of(&worker),
        Requirements {
            replicas: 1,
            ..Requirements::default()
        }
    );
    // A UDP port, a mount, and a port nobody else reaches.
    let game: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "game",
            "image": { "registry": "ghcr.io", "repository": "acme/game", "digest": V1 },
            "ports": [
                { "name": "play", "port": 7777, "protocol": "udp" },
                { "name": "debug", "port": 9000, "expose": "none" },
            ],
            "mounts": [{ "volume": "saves", "path": "/saves" }],
        }],
        "volumes": [{ "name": "saves" }],
    }))
    .unwrap();
    let needs = Requirements::of(&game);
    assert!(needs.udp && needs.volumes);
    assert!(
        !needs.tcp,
        "a port exposed to nobody needs no protocol of the target"
    );
    assert!(!needs.http && !needs.public_ingress);
}

#[test]
fn unmet_capabilities_are_named_one_by_one() {
    use super::{Protocols, Requirements, VolumeSupport};

    let everything = Requirements {
        tcp: true,
        udp: true,
        http: true,
        public_ingress: true,
        volumes: true,
        replicas: 5,
        autoscaling: false,
        gpu: false,
        privileged: false,
        operator: false,
    };
    // The control: a target that has all of it.
    let full = Capabilities {
        protocols: Protocols {
            tcp: true,
            udp: true,
            http: true,
        },
        public_ingress: true,
        volumes: VolumeSupport::Local,
        max_replicas: Some(5),
        ..Capabilities::default()
    };
    assert_eq!(
        full.unmet(&everything),
        [] as [crate::workload_target::requirements::Unmet; 0]
    );
    // A target that states no replica limit has none.
    let unlimited = Capabilities {
        max_replicas: None,
        ..full.clone()
    };
    assert_eq!(
        unlimited.unmet(&everything),
        [] as [crate::workload_target::requirements::Unmet; 0]
    );

    // A target that can do nothing: every need is named, by its capability key.
    let names: Vec<String> = Capabilities::default()
        .unmet(&everything)
        .into_iter()
        .map(|u| u.capability)
        .collect();
    assert_eq!(
        names,
        [
            "protocols.tcp",
            "protocols.udp",
            "protocols.http",
            "public_ingress",
            "volumes"
        ]
    );
    // Each one alone.
    for (caps, capability) in [
        (
            Capabilities {
                protocols: Protocols {
                    udp: false,
                    ..full.protocols
                },
                ..full.clone()
            },
            "protocols.udp",
        ),
        (
            Capabilities {
                volumes: VolumeSupport::None,
                ..full.clone()
            },
            "volumes",
        ),
        (
            Capabilities {
                max_replicas: Some(4),
                ..full.clone()
            },
            "max_replicas",
        ),
        (
            Capabilities {
                public_ingress: false,
                ..full.clone()
            },
            "public_ingress",
        ),
    ] {
        let unmet = caps.unmet(&everything);
        assert_eq!(unmet.len(), 1, "{capability}");
        assert_eq!(unmet[0].capability, capability);
        assert_ne!(unmet[0].message, "");
    }
    // A workload that needs nothing fits anywhere.
    assert_eq!(
        Capabilities::default().unmet(&Requirements::default()),
        [] as [crate::workload_target::requirements::Unmet; 0]
    );
}

#[test]
fn an_autoscale_policy_is_a_requirement_and_is_checked() {
    use super::Requirements;
    use crate::workload::Autoscale;

    let mut scaled = workload(V1, 2);
    let hash_before = scaled.hash();
    scaled.processes[0].autoscale = Some(Autoscale {
        min: 2,
        max: 6,
        cpu_target_pct: 70,
        memory_target_pct: None,
    });
    assert_ne!(
        scaled.hash(),
        hash_before,
        "a policy is part of the definition"
    );
    let needs = Requirements::of(&scaled);
    assert!(needs.autoscaling);
    assert_eq!(
        needs.replicas, 6,
        "the policy's max is what the target must allow"
    );
    let unmet = Capabilities::default().unmet(&needs);
    assert!(
        unmet.iter().any(|u| u.capability == "autoscaling"),
        "{unmet:?}"
    );
    // The control: a target that scales by load covers it.
    let able = Capabilities {
        autoscaling: true,
        ..Capabilities::default()
    };
    assert!(
        !able
            .unmet(&needs)
            .iter()
            .any(|u| u.capability == "autoscaling")
    );
    // A workload without a policy serialises as before (no `autoscale` key).
    assert!(!workload(V1, 2).canonical_json().contains("autoscale"));
    // Bounds.
    scaled.processes[0].autoscale = Some(Autoscale {
        min: 7,
        max: 6,
        cpu_target_pct: 0,
        memory_target_pct: Some(101),
    });
    let problems = scaled.problems();
    assert_eq!(
        problems
            .iter()
            .filter(|p| p.pointer.ends_with("/autoscale"))
            .count(),
        2,
        "{problems:?}"
    );
}

/// Spec 026 / H05 decisions 10a, 11 and 11a: privilege and GPUs are requirements; a target that
/// does not cover them answers which key is missing.
#[test]
fn privilege_and_gpus_are_requirements() {
    let mut w = workload(
        "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        1,
    );
    let needs = super::Requirements::of(&w);
    assert!(!needs.privileged && !needs.gpu);
    w.processes[0].runtime = Some(crate::workload::RuntimeOptions {
        cap_add: vec!["NET_BIND_SERVICE".into()],
        ..crate::workload::RuntimeOptions::default()
    });
    assert!(
        !super::Requirements::of(&w).privileged,
        "an allow-listed capability"
    );
    w.processes[0].runtime = Some(crate::workload::RuntimeOptions {
        devices: vec!["/dev/fuse".into()],
        ..crate::workload::RuntimeOptions::default()
    });
    w.processes[0].resources.gpu = Some(crate::workload::GpuRequest::Count(1));
    let needs = super::Requirements::of(&w);
    assert!(needs.privileged && needs.gpu);
    let none = super::Capabilities::default();
    let keys: Vec<String> = none
        .unmet(&needs)
        .into_iter()
        .map(|u| u.capability)
        .collect();
    assert!(
        keys.contains(&"privileged_allowed".to_owned()) && keys.contains(&"gpu".to_owned()),
        "{keys:?}"
    );
    let all = super::Capabilities {
        privileged_allowed: true,
        gpu: true,
        ..super::Capabilities::default()
    };
    let keys: Vec<String> = all
        .unmet(&needs)
        .into_iter()
        .map(|u| u.capability)
        .collect();
    assert!(!keys.contains(&"privileged_allowed".to_owned()) && !keys.contains(&"gpu".to_owned()));
    // An option that is not valid is a workload problem, with its pointer.
    w.processes[0].runtime = Some(crate::workload::RuntimeOptions {
        sysctls: [("vm.swappiness".to_owned(), "10".to_owned())].into(),
        ..crate::workload::RuntimeOptions::default()
    });
    assert!(
        w.problems()
            .iter()
            .any(|p| p.pointer == "/processes/0/runtime/sysctls/vm.swappiness")
    );
}

/// Spec 028 decision 30: a platform target's settings may name the staff scope a placement onto it
/// needs; a workspace's own target never needs one, whatever its settings say (the control).
#[test]
fn a_platform_target_may_name_the_staff_scope_its_placements_need() {
    let mut platform = TargetRow::new("tgt_1", TargetKind::Gitops, "fleet");
    assert_eq!(platform.staff_scope(), None, "no scope named");
    platform.config = json!({ super::STAFF_SCOPE_KEY: "admin:apps" });
    assert_eq!(platform.staff_scope(), Some("admin:apps"));
    platform.config = json!({ super::STAFF_SCOPE_KEY: "" });
    assert_eq!(platform.staff_scope(), None, "an empty name is none");

    let mut own = TargetRow::new("tgt_2", TargetKind::Gitops, "mine");
    own.workspace = Some(WorkspaceId::new());
    own.config = json!({ super::STAFF_SCOPE_KEY: "admin:apps" });
    assert_eq!(own.staff_scope(), None, "a workspace's own target");
}

// ── runs (spec 040) ─────────────────────────────────────────────────────────────────────────

const RUN_DIGEST: &str =
    "ghcr.io/acme/shop@sha256:0000000000000000000000000000000000000000000000000000000000000001";

#[test]
fn a_run_request_says_what_is_wrong_before_anything_starts() {
    use super::RunRequest;
    let cases: Vec<(RunRequest, &str)> = vec![
        (
            RunRequest::new(vec!["x".into()]),
            "give `process` or `image`",
        ),
        (
            serde_json::from_value(
                json!({ "process": "web", "image": RUN_DIGEST, "command": ["x"] }),
            )
            .unwrap(),
            "give `process` or `image`, not both",
        ),
        (RunRequest::new(vec!["x".into()]).in_process("web"), ""),
        (
            RunRequest::new(Vec::new()).in_process("web"),
            "a run has a command",
        ),
        (
            RunRequest::new(vec!["x".into()]).from_image("ghcr.io/acme/shop:latest"),
            "an image is given by digest (`…@sha256:…`)",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .in_process("web")
                .with_helper_bin(),
            "only a system run mounts the agent's tools or a scratch directory",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .in_process("web")
                .with_scratch(64),
            "only a system run mounts the agent's tools or a scratch directory",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .in_process("web")
                .with_deadline(86_401),
            "a deadline is between 1 and 86400 seconds",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .in_process("web")
                .with_stdin("y".repeat(1024 * 1024 + 1)),
            "standard input is at most 1 MiB",
        ),
        // Spec 040 decision 16: an `exec` run is its replica's, as the replica is.
        (
            RunRequest::new(vec!["x".into()])
                .in_process("web")
                .in_replica()
                .with_env("REPORT_DAY", "monday"),
            "",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .from_image(RUN_DIGEST)
                .in_replica(),
            "an `exec` run runs in a replica of a process: give `process`",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .in_process("web")
                .in_replica()
                .without_network(),
            "an `exec` run has its replica's network",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .in_process("web")
                .in_replica()
                .with_stdin("y"),
            "an `exec` run takes no standard input",
        ),
    ];
    for (request, want) in cases {
        let got = request.problems();
        if want.is_empty() {
            assert!(got.is_empty(), "{request:?}: {got:?}");
        } else {
            assert!(got.iter().any(|p| p == want), "{want} in {got:?}");
        }
    }
    // Control: a system run with the helper, scratch, input and no network is right.
    let backup = RunRequest::new(vec!["/ever/bin/ever-backup-helper".into(), "dump".into()])
        .from_image(RUN_DIGEST)
        .system()
        .with_helper_bin()
        .with_scratch(1024)
        .with_stdin("https://bucket.example/part-1?sig=x")
        .without_network()
        .with_deadline(21_600);
    assert!(backup.problems().is_empty(), "{:?}", backup.problems());
    assert_eq!(backup.deadline_s(), 21_600);
    assert_eq!(RunRequest::new(vec!["x".into()]).deadline_s(), 3_600);
}

#[test]
fn a_run_never_prints_its_input() {
    use super::RunRequest;
    let secret = "https://bucket.example/part-1?X-Amz-Signature=s3cr3t";
    let request = RunRequest::new(vec!["x".into()])
        .from_image(RUN_DIGEST)
        .system()
        .with_stdin(secret);
    let printed = format!("{request:?}");
    assert!(!printed.contains("s3cr3t"), "{printed}");
    assert!(
        printed.contains(&format!("RunStdin({} bytes)", secret.len())),
        "{printed}"
    );
    // It still travels to the target, which must give it to the run.
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(wire["stdin"], secret);
    assert_eq!(wire["kind"], "system");
}

#[test]
fn a_user_run_written_before_its_new_fields_reads_as_it_did() {
    use super::{RunKind, RunNetwork, RunRequest};
    let old = json!({ "process": "web", "command": ["true"], "interactive": false });
    let request: RunRequest = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(
        (request.kind, request.network),
        (RunKind::User, RunNetwork::Environment)
    );
    assert_eq!(serde_json::to_value(&request).unwrap(), old);
}

#[test]
fn a_run_state_or_reason_a_newer_agent_reports_reads_as_unknown() {
    use super::{RunReason, RunState, RunStatus};
    let status: RunStatus = serde_json::from_value(
        json!({ "state": "hibernating", "reason": "evicted", "exit_code": 1 }),
    )
    .unwrap();
    assert_eq!(status.state, RunState::Unknown);
    assert_eq!(status.reason, Some(RunReason::Other));
    let timed_out: RunStatus =
        serde_json::from_value(json!({ "state": "timed_out", "reason": "timeout" })).unwrap();
    assert!(timed_out.state.ended());
    assert_eq!(timed_out.reason, Some(RunReason::Timeout));
    assert!(!RunState::Running.ended() && !RunState::Unknown.ended());
}

/// Spec 035 / H14: an operator's workload (a database on a cluster) stores through the cluster's
/// storage classes, so a cluster with one serves its volumes; a node target without persistent
/// storage still refuses it, and so does a cluster without a storage class.
#[test]
fn an_operators_volumes_are_the_clusters_storage_classes() {
    use super::{Requirements, VolumeSupport};

    let mut workload = Workload::empty();
    workload.volumes = vec![crate::workload::WorkloadVolume::named(
        "data",
        None,
        Some(1024),
    )];
    let plain = Requirements::of(&workload);
    workload.cluster_objects =
        vec![json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster" })];
    let operator = Requirements::of(&workload);
    assert!(operator.operator && operator.volumes && !plain.operator);

    let cluster = Capabilities {
        storage_classes: vec!["standard".to_owned()],
        ..Capabilities::default()
    };
    assert_eq!(
        cluster.unmet(&operator),
        [] as [crate::workload_target::requirements::Unmet; 0]
    );
    let named = |caps: &Capabilities, needs: &Requirements| -> Vec<String> {
        caps.unmet(needs)
            .into_iter()
            .map(|u| u.capability)
            .collect()
    };
    assert_eq!(
        named(&cluster, &plain),
        ["volumes"],
        "the control: a process's own volume"
    );
    assert_eq!(
        named(&Capabilities::default(), &operator),
        ["volumes"],
        "no storage class"
    );
    let node = Capabilities {
        volumes: VolumeSupport::Local,
        ..Capabilities::default()
    };
    assert!(node.unmet(&operator).is_empty() && node.unmet(&plain).is_empty());
}

/// Spec 040 decision 26: the built-in tasks by name, each with a five-field default schedule (the
/// `jobs` plugin parses it); a name that is not one is none.
#[test]
fn a_server_task_reads_and_writes_by_its_name() {
    use super::ServerTask;
    for task in ServerTask::ALL {
        assert_eq!(ServerTask::parse(task.as_str()), Some(task));
        assert_eq!(
            serde_json::to_value(task).unwrap(),
            serde_json::json!(task.as_str())
        );
        assert_eq!(task.default_schedule().split_whitespace().count(), 5);
    }
    assert_eq!(ServerTask::parse("engine.wipe"), None);
}

/// Spec 040 decision 27: a host task runs on the server itself as a user of the host, with
/// nothing of One's (no variable, input, mount, limit or mode), its command at most 64 KiB.
#[test]
fn a_host_task_has_a_host_user_and_nothing_of_ones() {
    use super::RunRequest;
    let cases: Vec<(RunRequest, &str)> = vec![
        // Spec 040 decision 27: a host task runs on the server itself, with nothing of One's.
        (
            RunRequest::new(vec!["sh".into(), "-c".into(), "df -h".into()]).on_host("root"),
            "",
        ),
        (
            RunRequest::new(vec!["x".into()]).on_host("Root"),
            "`Root` is not a user name of a host",
        ),
        (
            RunRequest::new(vec!["x".into()])
                .on_host("root")
                .with_env("KEY", "v"),
            "a host task takes no variables, input, mounts, limits or mode of One's",
        ),
        (
            RunRequest::new(vec!["sh".into(), "-c".into(), "x".repeat(64 * 1024)]).on_host("root"),
            "a host task's command or script is at most 64 KiB",
        ),
    ];
    for (request, want) in cases {
        let got = request.problems();
        if want.is_empty() {
            assert!(got.is_empty(), "{request:?}: {got:?}");
        } else {
            assert!(got.iter().any(|p| p == want), "{want} in {got:?}");
        }
    }
}
