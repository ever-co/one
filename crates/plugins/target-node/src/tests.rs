//! The adapter over the agent's own runtime code ([`crate::testing`]: `workloads` on the fake
//! engine, behind a link that keeps a task journal by key).

use std::sync::Arc;
use std::time::Duration;

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Observed, PlanAction, ProcessState, Subject, TargetCx, TargetError, TargetKind,
    TargetRow, WorkloadTarget,
};
use serde_json::json;

use crate::NodeTarget;
use crate::testing::{InProcessNode, Nodes};

fn setup() -> (Arc<InProcessNode>, NodeTarget, TargetRow) {
    let nodes = Nodes::new();
    let node = nodes.add("tgt_node1");
    let adapter = NodeTarget::new(nodes.directory())
        .with_wait(Duration::from_mins(1), Duration::from_millis(5));
    (
        node,
        adapter,
        TargetRow::new("tgt_node1", TargetKind::Node, "node-1"),
    )
}

fn workload(digest: &str, replicas: u32, setting: &str) -> Workload {
    serde_json::from_value(json!({
        "processes": [
            {
                "name": "web",
                "image": { "registry": "ghcr.io", "repository": "acme/web", "digest": digest },
                "env": [{ "name": "SETTING", "value": setting }],
                "ports": [{ "name": "http", "port": 8080 }],
                "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } },
                "resources": { "cpu_millis": 500, "memory_mib": 256 },
                "replicas": replicas,
            },
            {
                "name": "worker",
                "image": { "registry": "ghcr.io", "repository": "acme/web", "digest": digest },
                "restart": "on-failure",
            },
        ],
    }))
    .unwrap()
}

fn digest(d: char) -> String {
    format!("sha256:{}", d.to_string().repeat(64))
}

fn subject(resource: &str) -> Subject {
    Subject::new(WorkspaceId::new(), "prj_1", "env_prod", resource)
}

fn key(text: &str) -> IdempotencyKey {
    IdempotencyKey::derived(text)
}

async fn deploy(
    adapter: &NodeTarget,
    target: &TargetRow,
    subject: &Subject,
    desired: &Workload,
    key: &IdempotencyKey,
) -> ever_one_deploy_api::workload_target::Applied {
    let cx = TargetCx::new();
    let now = adapter.observe(&cx, target, subject).await.unwrap();
    let plan = adapter.plan(&cx, target, desired, &now).await.unwrap();
    adapter
        .apply(&cx, target, &plan, key.clone())
        .await
        .unwrap()
}

async fn look(adapter: &NodeTarget, target: &TargetRow, subject: &Subject) -> Observed {
    adapter
        .observe(&TargetCx::new(), target, subject)
        .await
        .unwrap()
}

/// A-H19-11 (target): each apply carries the jobs One holds suspended, read from the `jobs`
/// slot; a suspension made between two applies reaches the node as the whole set; an unlinked
/// node is unreachable.
#[tokio::test]
async fn suspended_jobs_reach_the_node_with_each_apply_and_between_them() {
    use ever_one_core::OneError;
    use ever_one_deploy_api::job_reports::{JobReportSink, JobReports, JobRunReport};
    use ever_one_deploy_api::workload::Job;

    struct Suspended;

    #[async_trait::async_trait]
    impl JobReportSink for Suspended {
        async fn report(&self, _report: JobRunReport) -> Result<(), OneError> {
            Ok(())
        }

        async fn suspended(&self, resource: &str) -> Result<Vec<String>, OneError> {
            Ok(if resource == "res_jobs" {
                vec!["nightly".into()]
            } else {
                Vec::new()
            })
        }
    }

    let (node, adapter, target) = setup();
    let slot = JobReports::new();
    slot.install(Arc::new(Suspended)).unwrap();
    let adapter = adapter.with_jobs(slot);
    let mut desired = workload(&digest('a'), 1, "x");
    for (name, cron) in [("nightly", "0 2 * * *"), ("hourly", "@hourly")] {
        let mut job = Job::new(name, "web", vec!["bin/task".into()]);
        job.schedule = Some(cron.into());
        desired.jobs.push(job);
    }
    let s = subject("res_jobs");
    deploy(&adapter, &target, &s, &desired, &key("jobs-1")).await;
    let held = |jobs: Vec<ever_one_node_proto::job::JobSpec>| {
        let mut out: Vec<(String, bool)> =
            jobs.into_iter().map(|j| (j.name, j.suspended)).collect();
        out.sort();
        out
    };
    assert_eq!(
        held(node.jobs().await),
        [("hourly".to_owned(), false), ("nightly".to_owned(), true)]
    );
    adapter
        .suspend_jobs(&TargetCx::new(), &target, &s, &["hourly".to_owned()])
        .await
        .unwrap();
    assert_eq!(
        held(node.jobs().await),
        [("hourly".to_owned(), true), ("nightly".to_owned(), false)]
    );
    node.set_connected(false);
    let refused = adapter
        .suspend_jobs(&TargetCx::new(), &target, &s, &[])
        .await
        .unwrap_err();
    assert!(matches!(refused, TargetError::Unreachable(_)), "{refused}");
}

/// A workload is planned, applied once per key, observed converged; a new definition
/// replaces its containers and a new replica count keeps them.
#[tokio::test]
async fn a_workload_runs_on_the_node_once_per_key() {
    let (node, adapter, target) = setup();
    let s = subject("res_a");
    let cx = TargetCx::new();
    let before = look(&adapter, &target, &s).await;
    assert!(before.is_absent());

    let first = workload(&digest('1'), 1, "a");
    let plan = adapter.plan(&cx, &target, &first, &before).await.unwrap();
    assert_eq!(plan.process("web").unwrap().action, PlanAction::Create);
    let applied = adapter
        .apply(&cx, &target, &plan, key("one"))
        .await
        .unwrap();
    assert!(!applied.replayed);
    assert_eq!(applied.changed, ["web", "worker"]);
    let now = look(&adapter, &target, &s).await;
    assert!(now.converged(&first), "{now:?}");
    let web = now.process("web").unwrap();
    assert_eq!(web.state, ProcessState::Running);
    assert_eq!(web.image_digest.as_deref(), Some(digest('1').as_str()));
    let again = adapter.plan(&cx, &target, &first, &now).await.unwrap();
    assert!(again.processes.iter().all(|l| l.action == PlanAction::Noop));

    // The same key again, even with another plan: a replay, nothing sent.
    let other = workload(&digest('2'), 1, "a");
    let other_plan = adapter.plan(&cx, &target, &other, &now).await.unwrap();
    let replay = adapter
        .apply(&cx, &target, &other_plan, key("one"))
        .await
        .unwrap();
    assert!(replay.replayed && replay.changed.is_empty());
    assert_eq!(node.applies(), 1);
    assert!(look(&adapter, &target, &s).await.converged(&first));

    // A new key: the new image replaces both processes.
    adapter
        .apply(&cx, &target, &other_plan, key("two"))
        .await
        .unwrap();
    let replaced = look(&adapter, &target, &s).await;
    assert!(replaced.converged(&other), "{replaced:?}");
    assert_eq!(
        replaced.process("web").unwrap().image_digest.as_deref(),
        Some(digest('2').as_str())
    );

    // Two replicas: an update in place, the first container stays.
    let wide = workload(&digest('2'), 2, "a");
    let wide_plan = adapter.plan(&cx, &target, &wide, &replaced).await.unwrap();
    assert_eq!(
        wide_plan.process("web").unwrap().action,
        PlanAction::UpdateInPlace
    );
    let _ = node.engine().take_calls();
    adapter
        .apply(&cx, &target, &wide_plan, key("three"))
        .await
        .unwrap();
    // The earlier definition's replicas may still be finishing their drain in the background;
    // none of the current definition's is removed by scaling up.
    let calls = node.engine().take_calls();
    let current = crate::compile::compile(&s, &wide).unwrap();
    let web = &current[0];
    assert!(
        calls
            .iter()
            .all(|c| c != &format!("remove {}", web.container_name(0))),
        "scaling up removed a container: {calls:?}"
    );
    assert!(look(&adapter, &target, &s).await.converged(&wide));
}

/// A-H05-18 (spec 026 / H05 decision 5, in process): replicas made before their process answered
/// on its resource's host are moved onto it by the next deploy with no restart: the plan says so,
/// no container is made or removed, and the next plan changes nothing. A ref's own instance of the
/// resource is not given the host.
#[tokio::test]
async fn a_running_process_answers_on_its_resources_host_without_a_restart() {
    use ever_one_deploy_api::workload::InternalHost;

    let (node, adapter, target) = setup();
    let s = subject("res_host");
    let cx = TargetCx::new();
    let before = workload(&digest('1'), 2, "a");
    deploy(&adapter, &target, &s, &before, &key("host-1")).await;
    let answers = |o: &Observed| {
        o.process("web")
            .and_then(|p| p.condition(crate::adapter::ANSWERS_ON))
            .and_then(|c| c.reason.clone())
    };
    let now = look(&adapter, &target, &s).await;
    assert_eq!(answers(&now).as_deref(), Some("web"));

    let host = "web.production.internal";
    let mut named = before.clone();
    named.internal_host = Some(InternalHost {
        host: host.into(),
        process: "web".into(),
    });
    let plan = adapter.plan(&cx, &target, &named, &now).await.unwrap();
    let line = plan.process("web").unwrap();
    assert_eq!(line.action, PlanAction::UpdateInPlace);
    assert_eq!(line.reasons, [format!("answers on `{host}`, no restart")]);
    assert_eq!(plan.process("worker").unwrap().action, PlanAction::Noop);
    assert!(
        !plan
            .warnings
            .iter()
            .any(|w| w.starts_with("this will restart")),
        "{:?}",
        plan.warnings
    );
    let _ = node.engine().take_calls();
    let applied = adapter
        .apply(&cx, &target, &plan, key("host-2"))
        .await
        .unwrap();
    assert_eq!(applied.changed, ["web"]);
    let calls = node.engine().take_calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("create ")
            || c.starts_with("remove ")
            || c.starts_with("stop ")),
        "{calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("rejoin ")).count(),
        2,
        "{calls:?}"
    );
    let after = look(&adapter, &target, &s).await;
    assert!(after.converged(&named), "{after:?}");
    assert_eq!(
        answers(&after).as_deref(),
        Some(format!("web {host}").as_str())
    );
    let again = adapter.plan(&cx, &target, &named, &after).await.unwrap();
    assert!(
        again.processes.iter().all(|l| l.action == PlanAction::Noop),
        "{again:?}"
    );

    // A ref's own instance: the environment's instance answers on the host, not this one.
    let mut own = s.clone();
    own.instance = Some("ins_1".into());
    let specs = crate::compile::compile(&own, &named).unwrap();
    assert!(specs.iter().all(|p| p.aliases.is_empty()));
    let specs = crate::compile::compile(&s, &named).unwrap();
    let web = specs.iter().find(|p| p.process == "web").unwrap();
    assert_eq!(web.aliases, [host]);
    let worker = specs.iter().find(|p| p.process == "worker").unwrap();
    assert!(worker.aliases.is_empty());
}

/// Two workloads on one node never overwrite each other; destroying one leaves the other, and
/// destroying again (or something absent) succeeds.
#[tokio::test]
async fn two_workloads_share_a_node_and_destroy_removes_only_one() {
    let (_node, adapter, target) = setup();
    let (a, b) = (subject("res_a"), subject("res_b"));
    let wa = workload(&digest('1'), 1, "a");
    let wb = workload(&digest('3'), 2, "b");
    deploy(&adapter, &target, &a, &wa, &key("a1")).await;
    deploy(&adapter, &target, &b, &wb, &key("b1")).await;
    assert!(look(&adapter, &target, &a).await.converged(&wa));
    assert!(look(&adapter, &target, &b).await.converged(&wb));

    let cx = TargetCx::new();
    adapter
        .destroy(&cx, &target, &a, key("a-gone"))
        .await
        .unwrap();
    assert!(look(&adapter, &target, &a).await.is_absent());
    assert!(look(&adapter, &target, &b).await.converged(&wb));
    adapter
        .destroy(&cx, &target, &a, key("a-gone"))
        .await
        .unwrap();
    adapter
        .destroy(&cx, &target, &subject("res_never"), key("never"))
        .await
        .unwrap();
    assert!(look(&adapter, &target, &b).await.converged(&wb));
}

/// What a node does not run yet is refused at plan time with the reason; an offline agent is
/// unreachable, never a failure.
#[tokio::test]
async fn unsupported_parts_are_refused_and_an_offline_node_is_unreachable() {
    let (node, adapter, target) = setup();
    let s = subject("res_a");
    let cx = TargetCx::new();
    let now = look(&adapter, &target, &s).await;
    let secret: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": { "registry": "ghcr.io", "repository": "acme/web", "digest": digest('1') },
            "env": [{ "name": "TOKEN", "resource_ref": { "resource": "db", "output": "url" } }],
        }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    }))
    .unwrap();
    let Err(TargetError::Invalid(why)) = adapter.plan(&cx, &target, &secret, &now).await else {
        panic!("a workload with an unresolved output and a route was planned");
    };
    assert!(
        why.contains("TOKEN") && why.contains("domains plugin"),
        "{why}"
    );

    node.set_connected(false);
    assert!(matches!(
        adapter.observe(&cx, &target, &s).await,
        Err(TargetError::Unreachable(_))
    ));
    let caps = adapter.capabilities(&target);
    assert!(caps.protocols.tcp && !caps.protocols.http && caps.logs && !caps.exec);
}

/// An image that cannot be pulled: the key fails as passing (cleaned on the node), and once the
/// image is there the same key applies.
#[tokio::test]
async fn a_failed_pull_is_transient_and_the_same_key_applies_later() {
    let (node, adapter, target) = setup();
    let s = subject("res_a");
    let cx = TargetCx::new();
    let desired = workload(&digest('9'), 1, "a");
    let missing = format!("ghcr.io/acme/web@{}", digest('9'));
    node.engine().refuse_pull(&missing);
    let now = look(&adapter, &target, &s).await;
    let plan = adapter.plan(&cx, &target, &desired, &now).await.unwrap();
    let Err(TargetError::Transient(why)) = adapter.apply(&cx, &target, &plan, key("pull")).await
    else {
        panic!("a failed pull was not transient");
    };
    assert!(why.contains("acme/web"), "{why}");
    assert!(
        why.starts_with("ImagePull: "),
        "typed (decision 16a): {why}"
    );
    node.engine().allow_pull(&missing);
    let applied = adapter
        .apply(&cx, &target, &plan, key("pull"))
        .await
        .unwrap();
    assert!(!applied.replayed);
    assert!(look(&adapter, &target, &s).await.converged(&desired));
}

/// Decision 19: the next release's image is pulled before its rollout, in the background,
/// once for the processes that share it; the rollout then pulls nothing. A node that is not
/// linked is unreachable, so the caller goes on without the pre-pull.
#[tokio::test]
async fn the_next_releases_image_is_pulled_ahead_and_the_rollout_pulls_nothing() {
    let (node, adapter, target) = setup();
    let s = subject("res_a");
    let cx = TargetCx::new();
    let desired = workload(&digest('7'), 1, "a");
    let image = format!("ghcr.io/acme/web@{}", digest('7'));
    adapter.prepull(&cx, &target, &s, &desired).await.unwrap();
    for _ in 0..12_000 {
        if node.engine().image_refs().contains(&image) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let calls = node.engine().take_calls();
    let pulls: Vec<&String> = calls.iter().filter(|c| c.starts_with("pull ")).collect();
    assert_eq!(pulls, [&format!("pull {image}")], "{calls:?}");

    deploy(&adapter, &target, &s, &desired, &key("ahead")).await;
    let calls = node.engine().take_calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("pull ")),
        "the rollout pulled nothing: {calls:?}"
    );
    assert!(look(&adapter, &target, &s).await.converged(&desired));

    node.set_connected(false);
    let next = workload(&digest('8'), 1, "a");
    assert!(matches!(
        adapter.prepull(&cx, &target, &s, &next).await,
        Err(TargetError::Unreachable(_))
    ));
}

/// Decision 14: a singleton is replaced stop-first (no earlier replica left beside the new one),
/// and the plan says so before the deploy.
#[tokio::test]
async fn a_singleton_is_replaced_stop_first_and_the_plan_says_so() {
    let (_node, adapter, target) = setup();
    let s = subject("res_a");
    let cx = TargetCx::new();
    let mut first = workload(&digest('1'), 1, "a");
    first.processes[0].singleton = true;
    let now = look(&adapter, &target, &s).await;
    let plan = adapter.plan(&cx, &target, &first, &now).await.unwrap();
    assert!(
        plan.warnings.iter().all(|w| !w.contains("singleton")),
        "nothing replaced yet"
    );
    adapter
        .apply(&cx, &target, &plan, key("single-1"))
        .await
        .unwrap();

    let mut next = workload(&digest('2'), 1, "a");
    next.processes[0].singleton = true;
    let now = look(&adapter, &target, &s).await;
    let plan = adapter.plan(&cx, &target, &next, &now).await.unwrap();
    assert!(
        plan.warnings.iter().any(|w| w.contains("singleton")),
        "{:?}",
        plan.warnings
    );
    adapter
        .apply(&cx, &target, &plan, key("single-2"))
        .await
        .unwrap();
    let after = look(&adapter, &target, &s).await;
    assert!(after.converged(&next), "{after:?}");
    assert!(after.processes[0].previous.is_none(), "{after:?}");
}

/// The node's names: per definition, on the project-environment's network, labelled.
#[test]
fn a_workload_compiles_to_named_processes_on_its_network() {
    let s = subject("res_a").with_instance("pr-7");
    let processes = crate::compile::compile(&s, &workload(&digest('1'), 2, "a")).unwrap();
    let web = &processes[0];
    assert_eq!(web.resource, "res_a@pr-7");
    assert_eq!(web.network, "ever-prj_1-env_prod");
    assert_eq!(web.scope(), "env_prod/res_a@pr-7");
    assert_eq!(web.image, format!("ghcr.io/acme/web@{}", digest('1')));
    assert_eq!(web.env["SETTING"], "a");
    assert_eq!((web.limits.cpu_millis, web.limits.memory_mib), (500, 256));
    assert!(web.container_name(1).starts_with("ever-res_a-pr-7-web-1-"));
    let wider = crate::compile::compile(&s, &workload(&digest('1'), 3, "a")).unwrap();
    assert_eq!(
        wider[0].container_name(0),
        web.container_name(0),
        "a replica count is not a new definition"
    );
    let other = crate::compile::compile(&s, &workload(&digest('1'), 2, "b")).unwrap();
    assert_ne!(other[0].container_name(0), web.container_name(0));
}

/// Spec 026 / H05 decision 5: a resource id belongs to one environment (spec 022), so the same
/// workload in two environments of one node, as a promotion runs it (the same-named resource of
/// the other environment, another id), takes two names, and so does a ref's own instance.
#[test]
fn two_environments_processes_take_distinct_names() {
    let workspace = WorkspaceId::new();
    let staging = Subject::new(workspace, "prj_1", "env_staging", "res_staging");
    let prod = Subject::new(workspace, "prj_1", "env_prod", "res_prod");
    let preview = staging.clone().with_instance("pr-7");
    let w = workload(&digest('1'), 2, "a");
    let names = |s: &Subject| -> Vec<String> {
        let processes = crate::compile::compile(s, &w).unwrap();
        processes
            .iter()
            .flat_map(|p| (0..p.replicas).map(|r| p.container_name(r)))
            .collect()
    };
    let (staging, prod, preview) = (names(&staging), names(&prod), names(&preview));
    assert_eq!(staging.len(), 3, "two of `web`, one of `worker`");
    for name in &staging {
        assert!(!prod.contains(name), "{name} in {prod:?}");
        assert!(!preview.contains(name), "{name} in {preview:?}");
    }
    assert!(
        prod.iter().all(|n| n.starts_with("ever-res_prod-")),
        "{prod:?}"
    );
}

/// Spec 037 / H16 decision 16: a process's metrics endpoint reaches the node's process, and so
/// its replicas' label; a process without one has neither.
#[test]
fn a_metrics_endpoint_reaches_the_nodes_process() {
    let s = subject("res_a");
    let mut w = workload(&digest('1'), 1, "a");
    let plain = crate::compile::compile(&s, &w).unwrap();
    assert!(plain[0].metrics.is_none());
    assert!(
        !plain[0]
            .labels(0, 1)
            .contains_key(ever_one_node_proto::runtime::LABEL_METRICS)
    );
    w.processes[0].metrics = Some(ever_one_deploy_api::workload::AppMetrics {
        port: 9100,
        path: "/metrics".into(),
    });
    let p = &crate::compile::compile(&s, &w).unwrap()[0];
    assert_eq!(p.metrics.as_ref().map(|m| m.port), Some(9100));
    assert_eq!(
        p.labels(0, 1)[ever_one_node_proto::runtime::LABEL_METRICS],
        format!("{}:9100/metrics", p.network)
    );
}

/// Spec 025 decision 12: a secret variable and a secret file go to the node as references
/// to the release (the node fetches their values just in time), a plain file with its content;
/// without a release a secret cannot reach a node.
#[test]
fn secrets_compile_to_references_to_their_release() {
    let pinned = json!({ "name": "DATABASE_URL", "pinned": [{ "secret": {
        "backend": "ever", "address": "db/url", "version": "2" } }] });
    let w: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": { "registry": "ghcr.io", "repository": "acme/web", "digest": digest('1') },
            "env": [ { "name": "MODE", "value": "prod" },
                     { "name": "DATABASE_URL", "secret_ref": pinned } ],
            "files": [
                { "mount_path": "/etc/app/key.pem", "mode": 256, "uid": 10,
                  "secret_ref": { "name": "TLS_KEY", "pinned": [{ "text": "x" }] } },
                { "mount_path": "/etc/app/app.toml", "mode": 292, "content": "port = 8080" },
            ],
        }],
    }))
    .unwrap();
    let s = subject("res_a");
    let refused = crate::compile::compile(&s, &w).unwrap_err();
    assert!(refused.contains("roll a release out"), "{refused}");
    assert!(
        crate::compile::problems(&w).is_empty(),
        "a plan does not refuse it"
    );
    let web = &crate::compile::compile_for(&s, &w, Some("rel_7")).unwrap()[0];
    assert_eq!(web.env.get("MODE").map(String::as_str), Some("prod"));
    assert!(!web.env.contains_key("DATABASE_URL"), "no value travels");
    assert_eq!(web.secret_env.len(), 1);
    assert_eq!(web.secret_env[0].name, "DATABASE_URL");
    assert_eq!(
        (
            web.secret_env[0].value_from.secret.as_str(),
            web.secret_env[0].value_from.release.as_str()
        ),
        ("DATABASE_URL", "rel_7")
    );
    let key = &web.files[0];
    assert_eq!(
        (key.path.as_str(), key.mode, key.uid),
        ("/etc/app/key.pem", 256, Some(10))
    );
    assert_eq!(
        key.secret
            .as_ref()
            .map(|r| (r.secret.as_str(), r.release.as_str())),
        Some(("/etc/app/key.pem", "rel_7"))
    );
    assert!(key.content.is_none());
    assert_eq!(web.files[1].content.as_deref(), Some("port = 8080"));
    // What the node keeps is references: an object with `secret` and `ref`, never a value.
    let kept = serde_json::to_value(web).unwrap();
    assert_eq!(
        kept["secret_env"][0]["value_from"],
        json!({ "secret": "DATABASE_URL", "ref": "rel_7" })
    );
}

/// Decisions 10a, 11 and 11a on the node target: the typed options and the GPU request reach
/// the node's process; privilege is allowed on a workspace's own server only; a replica running
/// as root is reported.
#[tokio::test]
async fn options_reach_the_node_and_privilege_is_a_workspace_servers() {
    let mut w = workload(&digest('1'), 1, "a");
    w.processes[0].resources.gpu = Some(ever_one_deploy_api::workload::GpuRequest::Count(1));
    w.processes[0].runtime = Some(
        serde_json::from_value(json!({
            "cap_add": ["NET_BIND_SERVICE"], "init": true, "shm_mib": 32,
            "ulimits": { "nofile": { "soft": 10, "hard": 20 } },
        }))
        .unwrap(),
    );
    let s = subject("res_a");
    let processes = crate::compile::compile(&s, &w).unwrap();
    let runtime = processes[0].runtime.clone().unwrap();
    assert_eq!(runtime.cap_add, ["NET_BIND_SERVICE"]);
    assert_eq!((runtime.init, runtime.shm_mib), (Some(true), Some(32)));
    assert_eq!(runtime.ulimits["nofile"].hard, 20);
    assert_eq!(
        processes[0].limits.gpu,
        Some(ever_one_node_proto::runtime::Gpu::Count(1))
    );
    assert!(
        processes[1].runtime.is_none(),
        "a process without options asks nothing"
    );

    let (_node, adapter, mut target) = setup();
    assert!(
        !adapter.capabilities(&target).privileged_allowed,
        "a platform target"
    );
    target.workspace = Some(WorkspaceId::new());
    assert!(
        adapter.capabilities(&target).privileged_allowed,
        "a workspace's own server"
    );

    // The fake image names no user: the replicas run as root, and the process says so.
    let applied = deploy(
        &adapter,
        &target,
        &s,
        &workload(&digest('1'), 1, "a"),
        &key("root"),
    )
    .await;
    assert!(!applied.replayed);
    let now = look(&adapter, &target, &s).await;
    let web = now.process("web").unwrap();
    assert!(
        web.condition("runs-as-root").is_some_and(|c| c.status),
        "{:?}",
        web.conditions
    );
}

/// Names for the routes test: the generated host, one bound domain, the rest refused; keeps what
/// the adapter says a node serves.
#[derive(Default)]
struct Named(std::sync::Mutex<Vec<ever_one_edge_api::Serving>>);

impl Named {
    fn last(&self) -> ever_one_edge_api::Serving {
        self.0
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("serving was recorded")
    }
}

#[async_trait::async_trait]
impl ever_one_edge_api::RouteNames for Named {
    async fn hosts(
        &self,
        owner: &ever_one_edge_api::RouteOwner,
        declared: &[String],
    ) -> Result<ever_one_edge_api::RouteHosts, ever_one_core::OneError> {
        Ok(ever_one_edge_api::RouteHosts {
            generated: format!("one-{}-shop.ever.app", owner.route),
            bound: vec!["shop.example".into()],
            refused: declared
                .iter()
                .filter(|h| h.as_str() != "shop.example")
                .map(|h| ever_one_edge_api::RefusedHost {
                    host: h.clone(),
                    reason: "verify the domain".into(),
                })
                .collect(),
        })
    }

    fn settings(&self) -> ever_one_edge_api::EdgeSettings {
        ever_one_edge_api::EdgeSettings::default()
    }

    async fn serving(
        &self,
        serving: &ever_one_edge_api::Serving,
    ) -> Result<(), ever_one_core::OneError> {
        self.0.lock().unwrap().push(serving.clone());
        Ok(())
    }
}

/// Spec H06 (plan §2): a workload's routes reach the node's edge as its scope, with
/// the generated host and the bound verified domain (never a host only its spec names), the
/// process's port as the upstream, and leave with the workload.
#[tokio::test]
async fn a_workloads_routes_reach_the_nodes_edge_and_leave_with_it() {
    let (node, adapter, mut target) = setup();
    // An IPv6-only node (decision 12a): what DNS points the served hosts at.
    target.addresses.v6 = vec!["2001:db8::5".into()];
    let recorder = Arc::new(Named::default());
    let names = ever_one_edge_api::EdgeNames::new();
    names.install(recorder.clone()).unwrap();
    let adapter = adapter.with_names(names);
    let s = subject("res_a");
    let cx = TargetCx::new();
    let mut desired = workload(&digest('1'), 1, "a");
    desired.routes = serde_json::from_value(json!([{
        "name": "web", "process": "web", "port": "http",
        "hosts": ["shop.example", "unverified.example"], "path": "/"
    }]))
    .unwrap();
    let now = look(&adapter, &target, &s).await;
    let plan = adapter.plan(&cx, &target, &desired, &now).await.unwrap();
    adapter
        .apply(&cx, &target, &plan, key("routes"))
        .await
        .unwrap();

    let served = node.edge_state().expect("the edge serves the route");
    let route = &served.http_routes[0];
    assert_eq!(route.id, "env_prod/res_a/web");
    assert_eq!(route.hosts, vec!["one-web-shop.ever.app", "shop.example"]);
    assert!(!route.hosts.iter().any(|h| h == "unverified.example"));
    // What the node serves is recorded for its DNS records.
    let serving = recorder.last();
    assert_eq!(serving.target, target.id);
    assert!(serving.v4.is_empty());
    assert_eq!(serving.v6, ["2001:db8::5"]);
    assert_eq!(serving.workload.resource, "res_a");
    assert_eq!(
        serving.routes,
        vec![(
            "web".to_owned(),
            vec![
                "one-web-shop.ever.app".to_owned(),
                "shop.example".to_owned()
            ]
        )]
    );

    // Once the replica is ready, the agent's refresh gives the route its address.
    node.refresh_edge().await;
    let served = node.edge_state().unwrap();
    let upstreams = &served.http_routes[0].upstreams;
    assert!(
        upstreams
            .iter()
            .all(|u| u.process == "env_prod/res_a/web" && u.port == 8080),
        "{upstreams:?}"
    );

    adapter
        .destroy(&cx, &target, &s, key("gone"))
        .await
        .unwrap();
    assert!(
        node.edge_state().unwrap().http_routes.is_empty(),
        "routes leave with the workload"
    );
    assert!(
        recorder.last().routes.is_empty(),
        "and so do its DNS records"
    );
}

/// Spec H06 decision 4a: a route behind the `platform` gate reaches the node's
/// edge with the gate and its roles, and its public paths; the node's agent asks One whether
/// each request passes.
#[tokio::test]
async fn a_gated_route_reaches_the_node_with_its_gate() {
    let (node, adapter, target) = setup();
    let names = ever_one_edge_api::EdgeNames::new();
    names.install(Arc::new(Named::default())).unwrap();
    let adapter = adapter.with_names(names);
    let s = subject("res_a");
    let cx = TargetCx::new();
    let mut desired = workload(&digest('1'), 1, "a");
    desired.routes = serde_json::from_value(json!([{
        "name": "web", "process": "web", "port": "http", "path": "/",
        "auth": { "platform": { "roles": ["admin"] } }, "public_paths": ["/healthz"],
    }]))
    .unwrap();
    assert!(
        crate::edge::problems(&desired).is_empty(),
        "the gate is served"
    );
    let now = look(&adapter, &target, &s).await;
    let plan = adapter.plan(&cx, &target, &desired, &now).await.unwrap();
    adapter
        .apply(&cx, &target, &plan, key("gated"))
        .await
        .unwrap();
    let served = node.edge_state().expect("the edge serves the route");
    let route = &served.http_routes[0];
    assert_eq!(
        route.auth,
        ever_one_edge_api::Auth::Platform {
            roles: vec!["admin".into()]
        }
    );
    assert_eq!(route.public_paths, vec!["/healthz"]);
}

/// A stored scope never keeps a key (decision 10a); the rest is kept as sent.
#[test]
fn a_stored_scope_never_keeps_a_key() {
    use ever_one_edge_api::{CertificateBundle, EdgeState};
    let state = EdgeState {
        generation: 7,
        certificates: vec![CertificateBundle {
            id: "crt_1".into(),
            hosts: vec!["shop.example.com".into()],
            chain_pem: "chain".into(),
            key_pem: "-----BEGIN PRIVATE KEY-----".into(),
            deliver_to: Vec::new(),
        }],
        ..EdgeState::default()
    };
    let stored = crate::scopes::kept(&state);
    assert!(stored.certificates.is_empty());
    assert_eq!(stored.generation, 7);
    assert!(
        !serde_json::to_string(&stored)
            .unwrap()
            .contains("PRIVATE KEY")
    );
}

/// A workload route splits by the certificates One holds for its hosts: the rest stay
/// on ACME under the route's own id; a route that is not the node's or One's to secure stays whole.
#[test]
fn a_route_splits_by_the_certificates_one_holds() {
    use ever_one_edge_api::{CertificateBundle, HttpRoute, Tls};

    use crate::edge::{of_route, split};
    let template = HttpRoute::new("production/res_a/web", &[], Vec::new());
    let hosts = vec![
        "one-web-shop.ever.app".to_owned(),
        "shop.example.com".to_owned(),
        "www.example.com".to_owned(),
    ];
    let bundle = |id: &str, host: &str| CertificateBundle {
        id: id.into(),
        hosts: vec![host.into()],
        chain_pem: "chain".into(),
        key_pem: "key".into(),
        deliver_to: Vec::new(),
    };
    let routes = split(
        &template,
        &hosts,
        &[
            bundle("crt_b", "www.example.com"),
            bundle("crt_a", "shop.example.com"),
        ],
        &[],
    );
    let got: Vec<(&str, &Tls, Vec<&str>)> = routes
        .iter()
        .map(|r| {
            (
                r.id.as_str(),
                &r.tls,
                r.hosts.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "production/res_a/web",
                &Tls::Acme,
                vec!["one-web-shop.ever.app"]
            ),
            (
                "production/res_a/web~crt_a",
                &Tls::Certificate { id: "crt_a".into() },
                vec!["shop.example.com"]
            ),
            (
                "production/res_a/web~crt_b",
                &Tls::Certificate { id: "crt_b".into() },
                vec!["www.example.com"]
            ),
        ]
    );
    assert!(
        routes
            .iter()
            .all(|r| of_route(&r.id, "production/res_a/web"))
    );
    assert!(!of_route("production/res_a/web2", "production/res_a/web"));
    // Every host has a certificate: no ACME route.
    let only = split(
        &template,
        &hosts[1..2],
        &[bundle("crt_a", "shop.example.com")],
        &[],
    );
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].id, "production/res_a/web~crt_a");
    // No certificate: one ACME route with every host.
    assert_eq!(split(&template, &hosts, &[], &[])[0].hosts, hosts);
    // Not the node's to secure: whole.
    let mut plain = template.clone();
    plain.tls = Tls::None;
    let whole = split(&plain, &hosts, &[bundle("crt_a", "shop.example.com")], &[]);
    assert_eq!((whole.len(), &whole[0].tls), (1, &Tls::None));
}

/// Hosts behind a trusted proxy (H06): a node route per set of trusted ranges
/// (`~upstream`, `~upstream-2`…), never ACME or a certificate, even one One holds for the host.
#[test]
fn hosts_behind_a_proxy_get_a_route_of_their_own() {
    use ever_one_edge_api::{CertificateBundle, HttpRoute, Tls};

    use crate::edge::{of_route, split};
    let template = HttpRoute::new("production/res_a/web", &[], Vec::new());
    let hosts = vec![
        "one-web-shop.ever.app".to_owned(),
        "shop.example.com".to_owned(),
        "www.example.com".to_owned(),
    ];
    let bundle = |id: &str, host: &str| CertificateBundle {
        id: id.into(),
        hosts: vec![host.into()],
        chain_pem: "chain".into(),
        key_pem: "key".into(),
        deliver_to: Vec::new(),
    };
    let edge = vec!["198.51.100.0/24".to_owned()];
    let other = vec!["192.0.2.0/24".to_owned()];
    let behind = split(
        &template,
        &hosts,
        &[bundle("crt_a", "shop.example.com")],
        &[
            ("shop.example.com".to_owned(), edge.clone()),
            ("www.example.com".to_owned(), other.clone()),
        ],
    );
    let got: Vec<(&str, &Tls, Vec<&str>)> = behind
        .iter()
        .map(|r| {
            (
                r.id.as_str(),
                &r.tls,
                r.hosts.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "production/res_a/web",
                &Tls::Acme,
                vec!["one-web-shop.ever.app"]
            ),
            (
                "production/res_a/web~upstream",
                &Tls::UpstreamTerminated { trusted: other },
                vec!["www.example.com"]
            ),
            (
                "production/res_a/web~upstream-2",
                &Tls::UpstreamTerminated { trusted: edge },
                vec!["shop.example.com"]
            ),
        ]
    );
    assert!(
        behind
            .iter()
            .all(|r| of_route(&r.id, "production/res_a/web"))
    );
    // Every host behind a proxy: no ACME route.
    let all_behind = split(
        &template,
        &hosts[1..2],
        &[],
        &[(
            "shop.example.com".to_owned(),
            vec!["198.51.100.0/24".to_owned()],
        )],
    );
    assert_eq!(all_behind.len(), 1);
    assert_eq!(all_behind[0].id, "production/res_a/web~upstream");
}

/// `workload` with a bind volume, a tmpfs in memory and one on disk, and a named volume, each
/// mounted by `web` (spec 034 / H13), and the mounts' extras from `extra` merged in by volume.
fn with_volumes(extra: &serde_json::Value) -> Workload {
    let mut w = serde_json::to_value(workload(&digest('1'), 1, "a")).unwrap();
    w["volumes"] = json!([
        { "name": "host", "kind": "bind", "host_path": "/srv/app" },
        { "name": "run", "kind": "tmpfs", "size_mib": 4 },
        { "name": "cache", "kind": "tmpfs", "medium": "disk", "size_mib": 100 },
        { "name": "data" },
    ]);
    let mut mounts = json!([
        { "volume": "host", "path": "/data", "sub_path": "current", "read_only": true },
        { "volume": "run", "path": "/run/app" },
        { "volume": "cache", "path": "/cache" },
        { "volume": "data", "path": "/var/lib/app" },
    ]);
    for m in mounts.as_array_mut().unwrap() {
        if let Some(more) = extra.get(m["volume"].as_str().unwrap()) {
            for (k, v) in more.as_object().unwrap() {
                m[k] = v.clone();
            }
        }
    }
    w["processes"][0]["mounts"] = mounts;
    serde_json::from_value(w).unwrap()
}

/// Spec 034 / H13 decisions 12 and 13 on nodes: a bind volume goes to the node as its host path
/// with the mount's sub-path, a tmpfs in memory as the engine's tmpfs with the mount's owner and
/// mode, one on disk as scratch; all three are echoed back, never created as node volumes.
#[test]
fn bind_and_tmpfs_volumes_compile_to_what_the_node_mounts() {
    let w = with_volumes(&json!({ "run": { "uid": 1000, "gid": 1000, "mode": 448 } }));
    assert_eq!(crate::compile::problems(&w), Vec::<String>::new());
    let s = subject("res_a");
    let web = &crate::compile::compile(&s, &w).unwrap()[0];
    let host = web.volumes.iter().find(|v| v.path == "/data").unwrap();
    assert_eq!(
        (
            host.host_path.as_deref(),
            host.sub_path.as_deref(),
            host.read_only,
            host.name.as_str()
        ),
        (Some("/srv/app"), Some("current"), true, "host")
    );
    let data = web
        .volumes
        .iter()
        .find(|v| v.path == "/var/lib/app")
        .unwrap();
    assert_eq!(
        (data.name.as_str(), data.host_path.as_deref()),
        ("ever-res_a-data", None)
    );
    assert_eq!(web.volumes.len(), 2, "tmpfs are not node volumes");
    let runtime = web.runtime.clone().unwrap();
    let run = runtime.tmpfs.iter().find(|t| t.path == "/run/app").unwrap();
    assert_eq!(
        (run.size_mib, run.uid, run.gid, run.mode),
        (4, Some(1000), Some(1000), Some(0o700))
    );
    assert_eq!(
        runtime
            .scratch
            .iter()
            .map(|t| (t.path.as_str(), t.size_mib))
            .collect::<Vec<_>>(),
        [("/cache", 100)]
    );
    let inline: Vec<String> = crate::compile::inline_volumes(&w)
        .into_iter()
        .map(|v| v.name)
        .collect();
    assert_eq!(inline, ["host", "run", "cache"]);
    let held: Vec<String> = crate::compile::volumes(&s, &w, crate::compile::NodeVolumes::default())
        .into_iter()
        .map(|v| v.name)
        .collect();
    assert_eq!(held, ["ever-res_a-data"]);
}

/// What a node cannot do yet is refused at plan with the reason: a named volume's sub-path and
/// owner, a disk tmpfs's owner (the volume helper), a bind volume's owner (never), file volumes.
#[test]
fn what_nodes_cannot_mount_yet_is_refused_with_its_reason() {
    for (extra, why) in [
        (
            json!({ "data": { "sub_path": "pg" } }),
            "sub_path of a named volume",
        ),
        (json!({ "data": { "uid": 999 } }), "named volume `data`"),
        (json!({ "cache": { "mode": 448 } }), "disk tmpfs `cache`"),
        (json!({ "host": { "uid": 0 } }), "never changes the owner"),
    ] {
        let problems = crate::compile::problems(&with_volumes(&extra));
        assert!(
            problems.len() == 1 && problems[0].contains(why),
            "{extra}: {problems:?}"
        );
    }
    // A file volume's file at the path of the process's own file: two files at one path.
    let mut files = serde_json::to_value(with_files("x")).unwrap();
    files["processes"][0]["files"] =
        json!([{ "mount_path": "/etc/nginx/nginx.conf", "mode": 292, "content": "y" }]);
    let files: Workload = serde_json::from_value(files).unwrap();
    let problems = crate::compile::problems(&files);
    assert!(
        problems.len() == 1
            && problems[0].contains("two files are mounted at `/etc/nginx/nginx.conf`"),
        "{problems:?}"
    );
    // Control: without the clash, nothing is refused.
    assert_eq!(
        crate::compile::problems(&with_files("x")),
        Vec::<String>::new()
    );
}

/// The `web` process of [`workload`] mounting a file volume `conf` at `/etc/nginx`: `nginx.conf`
/// with `content` and `conf.d/site.conf` with mode 0o440. No owner: the in-process node writes the
/// files as the test runs, and only root may give a file to another user.
fn with_files(content: &str) -> Workload {
    let mut w = serde_json::to_value(workload(&digest('1'), 1, "a")).unwrap();
    w["volumes"] = json!([{ "name": "conf", "kind": "file", "files": [
        { "path": "nginx.conf", "content": content },
        { "path": "conf.d/site.conf", "content": "server {}", "mode": 288 },
    ] }]);
    w["processes"][0]["mounts"] = json!([{ "volume": "conf", "path": "/etc/nginx/" }]);
    serde_json::from_value(w).unwrap()
}

/// Spec 034 / H13 decision 14 on nodes (A-H13-9): a file volume's files go to the
/// node as its process's files, at the mount's path joined with each item's, with their mode
/// (`0o444` unless set) and owner; a secret item is a reference to the release, never its value.
/// The process reports its hash as the workload has it, and its definition covers the files. A
/// release fetches a file volume's secret by its joined path.
#[test]
fn file_volumes_go_to_the_node_as_their_processes_files() {
    use ever_one_node_proto::runtime::{SecretKind, SecretOnNode};
    let mut w = serde_json::to_value(with_files("worker_processes 2;")).unwrap();
    // Owners only compile here; nothing is written.
    w["volumes"][0]["files"][1]["uid"] = json!(101);
    w["volumes"][0]["files"][1]["gid"] = json!(101);
    w["volumes"][0]["files"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "path": "tls.key", "uid": 101, "mode": 256,
            "secret_ref": { "name": "TLS_KEY", "pinned": [{ "secret": {
                "backend": "ever", "address": "tls/key", "version": "1" } }] },
        }));
    let w: Workload = serde_json::from_value(w).unwrap();
    let s = subject("res_a");
    let web = crate::compile::compile_for(&s, &w, Some("rel_1"))
        .unwrap()
        .into_iter()
        .find(|p| p.process == "web")
        .unwrap();
    let files: Vec<_> = web
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.mode, f.uid, f.gid, f.content.as_deref()))
        .collect();
    assert_eq!(
        files,
        [
            (
                "/etc/nginx/nginx.conf",
                0o444,
                None,
                None,
                Some("worker_processes 2;")
            ),
            (
                "/etc/nginx/conf.d/site.conf",
                0o440,
                Some(101),
                Some(101),
                Some("server {}")
            ),
            ("/etc/nginx/tls.key", 0o400, Some(101), None, None),
        ]
    );
    assert_eq!(
        web.files[2].secret,
        Some(SecretOnNode {
            secret: "/etc/nginx/tls.key".into(),
            release: "rel_1".into(),
        })
    );
    assert!(web.files[..2].iter().all(|f| f.secret.is_none()));
    // Not a volume on the node: no mount of it, nothing to create, echoed back as held.
    assert!(web.volumes.is_empty(), "{:?}", web.volumes);
    assert!(crate::compile::volumes(&s, &w, crate::compile::NodeVolumes::default()).is_empty());
    let inline: Vec<String> = crate::compile::inline_volumes(&w)
        .into_iter()
        .map(|v| v.name)
        .collect();
    assert_eq!(inline, ["conf"]);
    // The hash is the workload's process; the definition is the one with its files.
    let process = &w.processes[0];
    assert_eq!(web.spec_hash, w.process_hashes().get("web").cloned());
    assert_ne!(
        web.template.as_deref(),
        Some(ever_one_deploy_api::workload_target::template_hash(process).as_str())
    );
    // The release's secret is found by the joined path; another path is not a secret of it.
    let lowered = crate::compile::lowered(&w);
    let found =
        crate::secrets::reference(&lowered, "web", SecretKind::File, "/etc/nginx/tls.key").unwrap();
    assert_eq!(found.name, "TLS_KEY");
    assert!(
        crate::secrets::reference(&lowered, "web", SecretKind::File, "/etc/nginx/nginx.conf")
            .is_err()
    );
}

/// What the node reports once a rolling replace has settled: the supervisor runs at each look,
/// and a replace takes it a tick or two, as a rollout polls for it.
async fn settled(
    adapter: &NodeTarget,
    target: &TargetRow,
    subject: &Subject,
    desired: &Workload,
) -> Observed {
    let mut now = look(adapter, target, subject).await;
    for _ in 0..5 {
        if now.converged(desired) {
            break;
        }
        now = look(adapter, target, subject).await;
    }
    now
}

/// A-H13-9 on the node: the files are in the container, read-only, from the container's tmpfs;
/// the plan converges; new content replaces the process (and says so), a new replica count
/// alone does not, and the previous release brings the previous files back.
#[tokio::test]
async fn file_volume_content_is_per_release_and_rolls_back() {
    let (node, adapter, target) = setup();
    let cx = TargetCx::new();
    let s = subject("res_a");
    let mounted = |node: &InProcessNode| {
        let name = node.engine().running(&s.key(), "web").unwrap();
        let spec = node.engine().spec(&name).unwrap();
        spec.mounts
            .iter()
            .filter(|m| m.target.starts_with("/etc/nginx/"))
            .map(|m| {
                assert!(m.read_only, "{m:?}");
                (
                    m.target.clone(),
                    std::fs::read_to_string(&m.source).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };

    let first = with_files("worker_processes 1;");
    deploy(&adapter, &target, &s, &first, &key("one")).await;
    let now = look(&adapter, &target, &s).await;
    assert!(now.converged(&first), "{now:?}");
    assert_eq!(
        mounted(&node),
        [
            (
                "/etc/nginx/nginx.conf".to_owned(),
                "worker_processes 1;".to_owned()
            ),
            (
                "/etc/nginx/conf.d/site.conf".to_owned(),
                "server {}".to_owned()
            ),
        ]
    );
    let again = adapter.plan(&cx, &target, &first, &now).await.unwrap();
    assert!(again.is_noop(), "{again:?}");

    // New content: the process is replaced, and the plan says why.
    let second = with_files("worker_processes 4;");
    let plan = adapter.plan(&cx, &target, &second, &now).await.unwrap();
    let web = plan.process("web").unwrap();
    assert_eq!(web.action, PlanAction::Replace, "{plan:?}");
    assert_eq!(web.reasons, ["the files it mounts changed"]);
    assert_eq!(plan.process("worker").unwrap().action, PlanAction::Noop);
    assert!(
        plan.warnings
            .iter()
            .any(|w| w == "this will restart 1 process(es)"),
        "{plan:?}"
    );
    adapter
        .apply(&cx, &target, &plan, key("two"))
        .await
        .unwrap();
    let now = settled(&adapter, &target, &s, &second).await;
    assert!(now.converged(&second), "{now:?}");
    assert_eq!(mounted(&node)[0].1, "worker_processes 4;");

    // More replicas alone: updated in place (control for the replace above).
    let mut wider = second.clone();
    wider.processes[0].replicas = 2;
    let plan = adapter.plan(&cx, &target, &wider, &now).await.unwrap();
    assert_eq!(
        plan.process("web").unwrap().action,
        PlanAction::UpdateInPlace,
        "{plan:?}"
    );
    assert!(
        !plan
            .warnings
            .iter()
            .any(|w| w.starts_with("this will restart")),
        "{plan:?}"
    );

    // The previous release: its files come back.
    // The replica the replace stopped goes in the background (its drain); the rollback comes
    // once it is gone, as a person's would. (Rolling back to a definition whose replica is still
    // draining is the agent's rollout code's case, not this test's.)
    for _ in 0..6_000 {
        let webs = ever_one_runner_agent::engine::Engine::containers(&**node.engine())
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.name.starts_with("ever-res_a-web-"))
            .count();
        if webs == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    deploy(&adapter, &target, &s, &first, &key("three")).await;
    let now = settled(&adapter, &target, &s, &first).await;
    assert!(now.converged(&first), "{now:?}");
    assert_eq!(mounted(&node)[0].1, "worker_processes 1;");
}

/// Bind volumes are a workspace's own server's (decision 12): the capability says so, and a
/// platform node's plan refuses them even if placement were skipped. The node's deny list is
/// One's.
#[tokio::test]
async fn bind_volumes_are_a_workspace_servers_and_the_deny_lists_agree() {
    assert_eq!(
        ever_one_node_proto::volume::BIND_DENY,
        ever_one_deploy_api::mount_paths::BIND_DENY
    );
    let (_node, adapter, mut target) = setup();
    let cx = TargetCx::new();
    let s = subject("res_a");
    let w = with_volumes(&json!({}));
    let now = look(&adapter, &target, &s).await;
    assert!(
        !adapter.capabilities(&target).bind_mounts,
        "a platform node"
    );
    let Err(TargetError::Invalid(why)) = adapter.plan(&cx, &target, &w, &now).await else {
        panic!("a bind volume was planned on a platform node");
    };
    assert!(why.contains("workspace's own server"), "{why}");
    target.workspace = Some(WorkspaceId::new());
    assert!(adapter.capabilities(&target).bind_mounts);
    assert!(adapter.plan(&cx, &target, &w, &now).await.is_ok());
}

/// Decision 11: a named volume's IO limits go to the node on each mount of it, so every replica
/// of the process takes them; a volume without limits mounts as before (the control).
#[test]
fn io_limits_go_on_the_mounts_of_their_volume() {
    let mut w = serde_json::to_value(with_volumes(&json!({}))).unwrap();
    w["volumes"][3]["io_limits"] = json!({ "write_mbps": 5, "read_iops": 300 });
    let w: Workload = serde_json::from_value(w).unwrap();
    let web = &crate::compile::compile(&subject("res_a"), &w).unwrap()[0];
    let data = web
        .volumes
        .iter()
        .find(|v| v.path == "/var/lib/app")
        .unwrap();
    assert_eq!(
        data.io,
        Some(ever_one_node_proto::runtime::VolumeIo {
            write_mbps: Some(5),
            read_iops: Some(300),
            ..ever_one_node_proto::runtime::VolumeIo::default()
        })
    );
    assert!(
        web.volumes
            .iter()
            .filter(|v| v.path != "/var/lib/app")
            .all(|v| v.io.is_none())
    );
}

/// Decision 21 through the node: the adapter claims key rotation, sends
/// `volume.rekey` and `volume.reencrypt` by key version, and answers the agent's refusal; an
/// agent without the `image` driver (this in-process node) has no encrypted volume to rotate.
#[tokio::test]
async fn rotations_go_to_the_node_by_key_version() {
    use ever_one_deploy_api::volume_target::{
        ReencryptSpec, RekeySpec, VolumeAccess, VolumeDriver, VolumeRef, VolumeTarget,
    };
    let (_node, adapter, target) = setup();
    let caps = VolumeTarget::capabilities(&adapter, &target);
    assert!(caps.rekey && caps.reencrypt);
    let volume = VolumeRef {
        id: "res_v".into(),
        replica: None,
        external_name: VolumeRef::engine_name("res_v", None),
        driver: VolumeDriver::Image,
        class: None,
        node: Some("tgt_node1".into()),
        namespace: None,
        size_gib: 1,
        access: VolumeAccess::default(),
        encrypted: true,
        key_version: 1,
    };
    let cx = TargetCx::new();
    let rekey = RekeySpec {
        from_version: 1,
        to_version: 2,
    };
    let refused = adapter
        .rekey(&cx, &target, &volume, rekey)
        .await
        .unwrap_err();
    assert!(
        format!("{refused:?}").contains("no `image` driver"),
        "{refused:?}"
    );
    let reencrypt = ReencryptSpec {
        from_version: 1,
        to_version: 2,
        rate_mibps: 50,
    };
    let refused = adapter
        .reencrypt(&cx, &target, &volume, reencrypt)
        .await
        .unwrap_err();
    assert!(
        format!("{refused:?}").contains("no `image` driver"),
        "{refused:?}"
    );
}

/// A re-encryption the node still runs leaves the rotation under way (a transient
/// failure that says to run it again); a finished one ends it.
#[test]
fn a_running_reencryption_is_run_again() {
    use ever_one_node_proto::volume::{RotationState, VolumeRotation};
    let answer = |state| VolumeRotation {
        name: "ever-res_v".into(),
        to_version: 2,
        state,
    };
    assert!(crate::adapter::rotation_done(&answer(RotationState::Done)).is_ok());
    match crate::adapter::rotation_done(&answer(RotationState::Running)) {
        Err(TargetError::Transient(why)) => {
            assert!(why.contains("run the rotation again"), "{why}");
        }
        other => panic!("a running one is transient: {other:?}"),
    }
}

/// Holds the certificates of some hosts, and records what is delivered.
#[derive(Default)]
struct Holding {
    certificates: std::sync::Mutex<Vec<ever_one_edge_api::CertificateBundle>>,
    delivering: std::sync::Mutex<Vec<Vec<String>>>,
}

#[async_trait::async_trait]
impl ever_one_edge_api::RouteNames for Holding {
    async fn hosts(
        &self,
        _owner: &ever_one_edge_api::RouteOwner,
        _declared: &[String],
    ) -> Result<ever_one_edge_api::RouteHosts, ever_one_core::OneError> {
        Ok(ever_one_edge_api::RouteHosts {
            generated: String::new(),
            bound: Vec::new(),
            refused: Vec::new(),
        })
    }

    fn settings(&self) -> ever_one_edge_api::EdgeSettings {
        ever_one_edge_api::EdgeSettings::default()
    }

    async fn provided(
        &self,
        _workspace: WorkspaceId,
        hosts: &[String],
        _platform: bool,
    ) -> Result<Vec<ever_one_edge_api::CertificateBundle>, ever_one_core::OneError> {
        Ok(self
            .certificates
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.hosts.iter().any(|h| hosts.contains(h)))
            .cloned()
            .collect())
    }

    async fn delivering(
        &self,
        _workspace: WorkspaceId,
        _environment: &str,
        _resource: &str,
        hosts: &[String],
    ) -> Result<(), ever_one_core::OneError> {
        self.delivering.lock().unwrap().push(hosts.to_vec());
        Ok(())
    }
}

/// Spec H06 decision 10c: a process's certificate files get the certificate One
/// holds for their host, with each file it goes into; a host with none is refused by name; the
/// scope is stored with the delivered certificate's files but neither its chain nor its key;
/// a refresh finds a renewal (a new certificate) and delivers it to the same files.
#[tokio::test]
async fn certificate_files_get_their_certificate_and_its_renewal() {
    use ever_one_edge_api::{CertificateBundle, DeliverTo, EdgeNames};

    let held = |id: &str| CertificateBundle {
        id: id.into(),
        hosts: vec!["db.example.com".into()],
        chain_pem: format!("chain of {id}"),
        key_pem: format!("key of {id}"),
        deliver_to: Vec::new(),
    };
    let holding = Arc::new(Holding::default());
    holding.certificates.lock().unwrap().push(held("crt_1"));
    let names = EdgeNames::new();
    names.install(holding.clone()).unwrap();
    let w: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "db",
            "image": { "registry": "ghcr.io", "repository": "acme/db", "digest": digest('1') },
            "files": [
                { "mount_path": "/tls/chain.pem", "mode": 292,
                  "certificate": { "host": "db.example.com", "part": "chain" } },
                { "mount_path": "/tls/key.pem", "mode": 256,
                  "certificate": { "host": "db.example.com", "part": "key" } },
                { "mount_path": "/tls/other.pem", "mode": 256,
                  "certificate": { "host": "none.example.com", "part": "key" } },
            ],
        }],
    }))
    .unwrap();
    assert!(w.problems().is_empty(), "{:?}", w.problems());
    let s = subject("res_db");
    let process = crate::edge::process_key(&s, "db");
    let (state, refused) = crate::edge::scope_state(
        &names,
        &s,
        &w,
        &crate::edge::BasicUsers::new(),
        &std::collections::BTreeMap::new(),
        false,
        1,
    )
    .await
    .unwrap();
    assert_eq!(state.certificates.len(), 1);
    let sent = &state.certificates[0];
    assert_eq!(
        (sent.id.as_str(), sent.key_pem.as_str()),
        ("crt_1", "key of crt_1")
    );
    assert_eq!(
        sent.deliver_to,
        vec![
            DeliverTo {
                process: process.clone(),
                path: "/tls/chain.pem".into(),
            },
            DeliverTo {
                process: process.clone(),
                path: "/tls/key.pem".into(),
            },
        ]
    );
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].starts_with("no-certificate: none.example.com: One holds no certificate"));
    assert_eq!(
        holding.delivering.lock().unwrap().last().unwrap(),
        &vec!["db.example.com".to_owned(), "none.example.com".to_owned()]
    );

    // Stored without chain or key, with its files.
    let stored = crate::scopes::kept(&state);
    assert_eq!(stored.certificates.len(), 1);
    let kept = &stored.certificates[0];
    assert!(kept.chain_pem.is_empty() && kept.key_pem.is_empty());
    assert_eq!(kept.deliver_to, sent.deliver_to);

    // Unchanged: nothing moved. Renewed: the new certificate, to the same files.
    let mut again = Vec::new();
    let moved = crate::edge::redelivered(&names, &s, &stored.certificates, false, &mut again)
        .await
        .unwrap();
    assert!(!moved);
    assert_eq!(again[0].id, "crt_1");
    *holding.certificates.lock().unwrap() = vec![held("crt_2")];
    let mut renewed = Vec::new();
    let moved = crate::edge::redelivered(&names, &s, &stored.certificates, false, &mut renewed)
        .await
        .unwrap();
    assert!(moved);
    assert_eq!(
        (renewed[0].id.as_str(), renewed[0].key_pem.as_str()),
        ("crt_2", "key of crt_2")
    );
    assert_eq!(renewed[0].deliver_to, sent.deliver_to);
}

/// Decision 6's drivers on nodes: `image` for an encrypted `volume` resource's
/// volume, for one with IO limits and for every volume on a platform target, where the agent runs
/// the helper; `dir` otherwise and wherever it does not. An inline volume is never encrypted, and
/// one that requires it is refused at plan.
#[test]
fn volumes_take_decision_6s_drivers_where_the_node_holds_them() {
    use crate::compile::NodeVolumes;
    use ever_one_deploy_api::workload::WorkloadVolume;
    use ever_one_node_proto::volume::NodeDriver;
    let volume = |extra: serde_json::Value| -> WorkloadVolume {
        let mut v = json!({ "name": "data", "volume_id": "res_v" });
        for (k, value) in extra.as_object().unwrap() {
            v[k] = value.clone();
        }
        serde_json::from_value(v).unwrap()
    };
    let byo = NodeVolumes {
        image: true,
        encryption: true,
        platform: false,
    };
    let platform = NodeVolumes {
        platform: true,
        ..byo
    };
    let no_helper = NodeVolumes {
        image: false,
        encryption: false,
        platform: true,
    };
    let plain = volume(json!({}));
    let secret = volume(json!({ "encryption": "wanted" }));
    let limited = volume(json!({ "io_limits": { "read_mbps": 10 } }));
    assert_eq!(byo.choose(&plain), (NodeDriver::Dir, false));
    assert_eq!(byo.choose(&secret), (NodeDriver::Image, true));
    assert_eq!(byo.choose(&limited), (NodeDriver::Image, false));
    assert_eq!(platform.choose(&plain), (NodeDriver::Image, false));
    assert_eq!(platform.choose(&secret), (NodeDriver::Image, true));
    assert_eq!(no_helper.choose(&secret), (NodeDriver::Dir, false));
    let without_encryption = NodeVolumes {
        encryption: false,
        ..byo
    };
    assert_eq!(without_encryption.choose(&secret), (NodeDriver::Dir, false));
    let inline = volume(json!({ "volume_id": null, "encryption": "wanted" }));
    assert_eq!(
        byo.choose(&inline),
        (NodeDriver::Dir, false),
        "its key would be nobody's"
    );

    let caps = ever_one_deploy_api::workload_target::Capabilities {
        volume_drivers: vec!["dir".into(), "image".into()],
        volume_encryption: true,
        ..Default::default()
    };
    assert_eq!(NodeVolumes::of(&caps, false), byo);
    assert_eq!(
        NodeVolumes::of(
            &ever_one_deploy_api::workload_target::Capabilities::default(),
            true
        ),
        NodeVolumes {
            image: false,
            encryption: false,
            platform: true
        }
    );

    let required = with_volumes(&json!({}));
    let mut required = serde_json::to_value(required).unwrap();
    required["volumes"][3]["encryption"] = json!("required");
    let required: Workload = serde_json::from_value(required).unwrap();
    let problems = crate::compile::encryption_problems(&required);
    assert!(
        problems[0].contains("`data` requires encryption"),
        "{problems:?}"
    );
    assert!(crate::compile::encryption_problems(&with_volumes(&json!({}))).is_empty());
}

/// A node claims `dir` until its agent reports more, then what it reports.
#[test]
fn a_node_claims_the_volume_drivers_its_agent_reports() {
    let (_node, adapter, mut target) = setup();
    let caps = WorkloadTarget::capabilities(&adapter, &target);
    assert_eq!(caps.volume_drivers, ["dir"]);
    assert!(!caps.volume_encryption && !caps.volume_io_limits);
    target.capabilities.volume_drivers = vec!["dir".into(), "image".into()];
    target.capabilities.volume_encryption = true;
    target.capabilities.volume_io_limits = true;
    let caps = WorkloadTarget::capabilities(&adapter, &target);
    assert_eq!(caps.volume_drivers, ["dir", "image"]);
    assert!(caps.volume_encryption && caps.volume_io_limits);
}

/// Spec H06 decision 4: a route's options reach the node route as written, with the edge's
/// defaults for what is absent; a route with SSE never compresses.
#[test]
fn route_options_reach_the_node_route() {
    use ever_one_deploy_api::workload::Route;
    use ever_one_edge_api::{HttpRoute, Protocol};

    let r: Route = serde_json::from_value(json!({
        "name": "api", "process": "web", "port": "http",
        "strip_prefix": true, "add_prefix": "/v2", "protocol": "h2c", "websocket": false,
        "timeouts": { "read": 30 },
        "headers": { "response_set": { "X-Frame-Options": "DENY" }, "response_remove": ["Server"] },
        "redirects": [{ "from_path": "/old", "to": "/new", "status": 301 }],
        "ip_allow": ["10.0.0.0/8"],
        "rate_limit": { "requests_per_minute": 120 },
        "error_pages": { "502": "<p>Back soon</p>" },
    }))
    .unwrap();
    let mut route = HttpRoute::new("res_api/api", &["api.test"], Vec::new());
    crate::edge::with_options(&mut route, &r);
    assert!(route.strip_prefix);
    assert_eq!(route.add_prefix.as_deref(), Some("/v2"));
    assert_eq!(route.protocol, Protocol::H2c);
    assert!(!route.websocket);
    assert_eq!(
        (
            route.timeouts.read_s,
            route.timeouts.write_s,
            route.timeouts.idle_s
        ),
        (30, 60, 60)
    );
    assert!(route.compression, "on unless turned off");
    assert_eq!(route.headers.response_set["X-Frame-Options"], "DENY");
    assert_eq!(route.headers.response_remove, vec!["Server"]);
    assert_eq!(
        (
            route.redirects[0].from_path.as_str(),
            route.redirects[0].status
        ),
        ("/old", 301)
    );
    assert_eq!(route.ip_allow, vec!["10.0.0.0/8"]);
    let limit = route.rate_limit.clone().unwrap();
    assert_eq!(
        (limit.requests_per_minute, limit.burst, limit.key.as_str()),
        (120, 0, "ip")
    );
    // Decision 7a: the release's page, the installation's for the other codes.
    assert_eq!(route.error_pages[&502], "<p>Back soon</p>");
    assert_eq!(
        route.error_pages.get(&504),
        ever_one_edge_api::default_error_page(504).as_ref()
    );
    assert_eq!(
        route.error_pages.keys().copied().collect::<Vec<_>>(),
        [502, 503, 504]
    );

    // A rate limit is not served on a node yet: refused by name, as the proxy would refuse it.
    let limited: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": { "registry": "ghcr.io", "repository": "acme/web", "digest": digest('1') },
            "ports": [{ "name": "http", "port": 8080 }],
        }],
        "routes": [{ "name": "api", "process": "web", "port": "http",
                     "rate_limit": { "requests_per_minute": 120 } }],
    }))
    .unwrap();
    let refused = crate::edge::problems(&limited);
    assert!(
        refused
            .iter()
            .any(|p| p.contains("rate limits on a server")),
        "{refused:?}"
    );
    // Spec 088 decision 70: without an app gateway nobody could say who may open it.
    let mut app = limited;
    app.routes[0].rate_limit = None;
    assert!(crate::edge::problems(&app).is_empty());
    app.routes[0].auth = ever_one_deploy_api::workload::RouteAuth::App;
    let refused = crate::edge::problems(&app);
    assert!(
        refused.len() == 1 && refused[0].contains("no app gateway runs on this server"),
        "{refused:?}"
    );

    let events: Route = serde_json::from_value(json!({
        "name": "events", "process": "web", "port": "http", "sse": true, "compression": true,
    }))
    .unwrap();
    let mut sse = HttpRoute::new("res_api/events", &["api.test"], Vec::new());
    sse.sse = true;
    crate::edge::with_options(&mut sse, &events);
    assert!(!sse.compression, "never with SSE");
    assert!(sse.websocket && sse.redirects.is_empty() && sse.rate_limit.is_none());
    assert!(sse.error_pages[&503].contains("Service unavailable"));
}

/// Decision 25 through the node: the adapter claims `native` snapshots and records the node's
/// answer as One's snapshot (on the node, `crash`, under the volume's key version when it is
/// encrypted); an `app` snapshot is refused before the node is asked; an agent without the
/// `image` driver (this in-process node) refuses with the reason.
#[tokio::test]
async fn snapshots_go_to_the_node_and_come_back_as_ones() {
    use ever_one_deploy_api::volume_target::{
        Consistency, SnapshotKind, SnapshotLocation, SnapshotReason, SnapshotSpec, VolumeAccess,
        VolumeDriver, VolumeRef, VolumeTarget,
    };
    let (_node, adapter, target) = setup();
    assert_eq!(
        VolumeTarget::capabilities(&adapter, &target).snapshots,
        [SnapshotKind::Native, SnapshotKind::Archive]
    );
    let volume = VolumeRef {
        id: "res_v".into(),
        replica: None,
        external_name: VolumeRef::engine_name("res_v", None),
        driver: VolumeDriver::Image,
        class: None,
        node: Some("tgt_node1".into()),
        namespace: None,
        size_gib: 1,
        access: VolumeAccess::default(),
        encrypted: true,
        key_version: 3,
    };
    let spec = SnapshotSpec {
        id: "snap_1".into(),
        consistency: Consistency::Crash,
        reason: SnapshotReason::Manual,
    };
    let taken = crate::adapter::snapshot_of(
        &volume,
        &spec,
        ever_one_node_proto::volume::VolumeSnapshotOnNode {
            name: "ever-res_v".into(),
            snapshot: "snap_1".into(),
            location_ref: "/p/.snapshots/ever-res_v/snap_1.img".into(),
            size_bytes: Some(1024),
            created: true,
            kind: ever_one_node_proto::volume::NodeSnapshotKind::Native,
        },
    );
    // An archive is recorded as one, under the same key version.
    let archived = crate::adapter::snapshot_of(
        &volume,
        &spec,
        ever_one_node_proto::volume::VolumeSnapshotOnNode {
            name: "ever-res_v".into(),
            snapshot: "snap_1".into(),
            location_ref: "/p/.snapshots/ever-res_v/snap_1.tar.zst".into(),
            size_bytes: Some(512),
            created: true,
            kind: ever_one_node_proto::volume::NodeSnapshotKind::Archive,
        },
    );
    assert_eq!(
        (archived.kind, archived.key_version),
        (SnapshotKind::Archive, Some(3))
    );
    assert_eq!(
        (
            taken.kind,
            taken.location,
            taken.consistency,
            taken.key_version
        ),
        (
            SnapshotKind::Native,
            SnapshotLocation::Node,
            Consistency::Crash,
            Some(3)
        )
    );
    assert_eq!(taken.location_ref, "/p/.snapshots/ever-res_v/snap_1.img");

    let cx = TargetCx::new();
    let app = SnapshotSpec {
        consistency: Consistency::App,
        ..spec.clone()
    };
    let refused = adapter
        .snapshot(&cx, &target, &volume, &app)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, TargetError::Unsupported(_)),
        "{refused:?}"
    );
    let refused = adapter
        .snapshot(&cx, &target, &volume, &spec)
        .await
        .unwrap_err();
    assert!(
        format!("{refused:?}").contains("runs no volume helper"),
        "{refused:?}"
    );
}

/// A basic gate's users are htpasswd lines with bcrypt hashes; anything else is
/// refused by its line, never by its text; comments and blank lines are skipped.
#[test]
fn basic_users_are_bcrypt_htpasswd_lines() {
    let hash = format!("$2y$10${}", "a".repeat(53));
    let users = crate::edge::htpasswd(
        "admin",
        &format!("# the team\nada:{hash}\n\n  bob:{hash}  \n"),
    )
    .unwrap();
    assert_eq!(
        users.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(),
        ["ada", "bob"]
    );
    for (text, says) in [
        ("ada:hunter2".to_owned(), "line 1"),
        (format!("ada {hash}"), "not `name:hash`"),
        (format!("ada:{hash}\nada:{hash}"), "twice"),
        ("# nobody".to_owned(), "names no user"),
    ] {
        let why = crate::edge::htpasswd("admin", &text).unwrap_err();
        assert!(why.contains(says), "{why}");
        assert!(!why.contains("hunter2"), "the secret is never said: {why}");
    }
}

/// Decision 26 through the node: a restore goes to the node into the same volume,
/// from a native snapshot taken under the key version the volume holds now; a restore into a new
/// volume (a clone), from a CSI snapshot, or from a snapshot under a rotated-away key is refused
/// before the node is asked; the node is told whether it is a copy or an archive.
#[test]
fn a_restore_is_into_the_same_volume_from_a_nodes_snapshot_under_its_key() {
    use ever_one_deploy_api::volume_target::{
        Consistency, RestoreSpec, Snapshot, SnapshotKind, SnapshotLocation, VolumeAccess,
        VolumeDriver, VolumeRef,
    };
    use ever_one_node_proto::volume::NodeSnapshotKind;
    let volume = VolumeRef {
        id: "res_v".into(),
        replica: None,
        external_name: VolumeRef::engine_name("res_v", None),
        driver: VolumeDriver::Image,
        class: None,
        node: Some("tgt_node1".into()),
        namespace: None,
        size_gib: 1,
        access: VolumeAccess::default(),
        encrypted: true,
        key_version: 2,
    };
    let snapshot = |kind, key_version| Snapshot {
        id: "snap_1".into(),
        kind,
        location: SnapshotLocation::Node,
        location_ref: "/p/.snapshots/ever-res_v/snap_1.img".into(),
        size_bytes: None,
        consistency: Consistency::Crash,
        key_version,
    };
    let spec = |snapshot, into| RestoreSpec { snapshot, into };
    assert_eq!(
        crate::adapter::restorable(
            &volume,
            &spec(snapshot(SnapshotKind::Native, Some(2)), None)
        )
        .unwrap(),
        NodeSnapshotKind::Native
    );
    let rotated = crate::adapter::restorable(
        &volume,
        &spec(snapshot(SnapshotKind::Native, Some(1)), None),
    )
    .unwrap_err();
    assert!(
        matches!(&rotated, TargetError::Invalid(why) if why.contains("key version 1")),
        "{rotated:?}"
    );
    // An archive too, under the same key version; a CSI snapshot is no node's.
    assert_eq!(
        crate::adapter::restorable(
            &volume,
            &spec(snapshot(SnapshotKind::Archive, Some(2)), None)
        )
        .unwrap(),
        NodeSnapshotKind::Archive
    );
    assert!(matches!(
        crate::adapter::restorable(
            &volume,
            &spec(snapshot(SnapshotKind::Archive, Some(1)), None)
        ),
        Err(TargetError::Invalid(_))
    ));
    assert!(matches!(
        crate::adapter::restorable(&volume, &spec(snapshot(SnapshotKind::Csi, Some(2)), None)),
        Err(TargetError::Unsupported(_))
    ));
    // An archive uploaded to storage is not the node's to restore.
    let stored = Snapshot {
        location: SnapshotLocation::Storage,
        ..snapshot(SnapshotKind::Archive, Some(2))
    };
    let refused = crate::adapter::restorable(&volume, &spec(stored, None)).unwrap_err();
    assert!(
        matches!(&refused, TargetError::Unsupported(why) if why.contains("not kept on the node")),
        "{refused:?}"
    );
    assert!(matches!(
        crate::adapter::restorable(
            &volume,
            &spec(
                snapshot(SnapshotKind::Native, Some(2)),
                Some(volume.clone())
            )
        ),
        Err(TargetError::Unsupported(_))
    ));
    let plain = VolumeRef {
        encrypted: false,
        ..volume.clone()
    };
    assert!(
        crate::adapter::restorable(&plain, &spec(snapshot(SnapshotKind::Native, None), None))
            .is_ok()
    );
}

/// A route's hosts split by their rules. The generated host of a non-production
/// environment answers `noindex`, a domain that opted in answers HSTS, the others keep the
/// route's id; a route whose hosts share one rule stays whole; a route's own `X-Robots-Tag` wins,
/// and HSTS goes on HTTPS routes only.
#[test]
fn a_routes_hosts_split_by_their_rules() {
    use ever_one_edge_api::{HostRule, HttpRoute, Tls};

    use crate::edge::{of_route, with_host_rules};
    let base = "staging/res_a/web";
    let mut route = HttpRoute::new(
        base,
        &[
            "one-web-shop.ever.app",
            "shop.example.com",
            "www.example.com",
        ],
        Vec::new(),
    );
    route.tls = Tls::Acme;
    let rule = |host: &str, noindex: bool, hsts: bool| HostRule {
        host: host.into(),
        noindex,
        hsts,
        redirect_to: None,
    };
    let rules = vec![
        rule("one-web-shop.ever.app", true, false),
        rule("shop.example.com", false, true),
    ];
    let routes = with_host_rules(vec![route.clone()], &rules);
    let got: Vec<(&str, Vec<&str>, bool, bool)> = routes
        .iter()
        .map(|r| {
            (
                r.id.as_str(),
                r.hosts.iter().map(String::as_str).collect(),
                r.noindex,
                r.hsts,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (base, vec!["www.example.com"], false, false),
            (
                "staging/res_a/web~hsts",
                vec!["shop.example.com"],
                false,
                true
            ),
            (
                "staging/res_a/web~noindex",
                vec!["one-web-shop.ever.app"],
                true,
                false
            ),
        ]
    );
    assert!(routes.iter().all(|r| of_route(&r.id, base)));

    // A host its domain redirects serves only the redirect, under its own node route, with
    // HSTS when its domain has it and never `noindex`.
    let mut redirected = rules.clone();
    redirected.push(HostRule {
        host: "www.example.com".into(),
        noindex: true,
        hsts: true,
        redirect_to: Some("example.com".into()),
    });
    let routes = with_host_rules(vec![route.clone()], &redirected);
    let to = routes
        .iter()
        .find(|r| r.hosts == ["www.example.com"])
        .unwrap();
    assert_eq!(to.id, "staging/res_a/web~to-example.com-hsts");
    assert_eq!(to.host_redirect.as_deref(), Some("example.com"));
    assert!(!to.noindex);
    assert!(to.hsts);
    assert_eq!(routes.len(), 3, "{routes:?}");
    assert!(
        routes
            .iter()
            .filter(|r| r.hosts != ["www.example.com"])
            .all(|r| r.host_redirect.is_none())
    );
    assert!(routes.iter().all(|r| of_route(&r.id, base)));

    // One rule for every host: the route stays whole, under its own id.
    let mut alone = route.clone();
    alone.hosts = vec!["one-web-shop.ever.app".into()];
    let whole = with_host_rules(vec![alone.clone()], &rules);
    assert_eq!(
        (whole.len(), whole[0].id.as_str(), whole[0].noindex),
        (1, base, true)
    );

    // The route's own `X-Robots-Tag` wins; HSTS needs HTTPS.
    alone
        .headers
        .response_set
        .insert("x-robots-tag".into(), "all".into());
    assert!(!with_host_rules(vec![alone], &rules)[0].noindex);
    let mut plain = route;
    plain.tls = Tls::None;
    plain.hosts = vec!["shop.example.com".into()];
    let plain = with_host_rules(vec![plain], &rules);
    assert!(!plain[0].hsts);
    assert_eq!(with_host_rules(plain.clone(), &[]), plain);
}

/// Spec H06 decision 16: a layer-4 route goes to the node on the port allocated to
/// it, with its process port as the upstream and its options as written; a node whose agent
/// reports no `layer4` module refuses the workload's layer-4 routes by name.
#[tokio::test]
async fn layer4_routes_reach_the_node_on_their_ports() {
    use ever_one_edge_api::{EdgeNames, L4Protocol, L4Tls, ProxyProtocol};

    let w: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "mq",
            "image": { "registry": "ghcr.io", "repository": "acme/mq", "digest": digest('1') },
            "ports": [
                { "name": "amqp", "port": 5672, "expose": "public" },
                { "name": "beacon", "port": 9999, "protocol": "udp", "expose": "public" },
            ],
        }],
        "l4_routes": [
            { "name": "amqp", "process": "mq", "port": "amqp", "ip_allow": ["10.0.0.0/8"],
              "proxy_protocol": "v2", "health": { "interval_s": 5 } },
            { "name": "beacon", "process": "mq", "port": "beacon" },
        ],
    }))
    .unwrap();
    assert!(w.problems().is_empty(), "{:?}", w.problems());
    let s = subject("res_mq");
    let ports = std::collections::BTreeMap::from([
        ("amqp".to_owned(), 10_000),
        ("beacon".to_owned(), 10_001),
    ]);
    let (state, refused) = crate::edge::scope_state(
        &EdgeNames::new(),
        &s,
        &w,
        &crate::edge::BasicUsers::new(),
        &ports,
        false,
        1,
    )
    .await
    .unwrap();
    assert!(refused.is_empty() && state.http_routes.is_empty());
    let amqp = &state.l4_routes[0];
    assert_eq!(
        (amqp.id.as_str(), amqp.node_port, amqp.protocol, &amqp.tls),
        (
            crate::edge::route_id(&s, "amqp").as_str(),
            10_000,
            L4Protocol::Tcp,
            &L4Tls::None
        )
    );
    assert_eq!(
        amqp.upstreams[0].process,
        crate::edge::process_key(&s, "mq")
    );
    assert_eq!(amqp.upstreams[0].port, 5672);
    assert_eq!(
        (amqp.ip_allow.as_slice(), amqp.proxy_protocol),
        (["10.0.0.0/8".to_owned()].as_slice(), ProxyProtocol::V2)
    );
    let health = amqp.health.as_ref().unwrap();
    assert_eq!(
        (
            health.http_path.as_deref(),
            health.interval_s,
            health.timeout_s
        ),
        (None, 5, 5)
    );
    let beacon = &state.l4_routes[1];
    assert_eq!(
        (beacon.node_port, beacon.protocol),
        (10_001, L4Protocol::Udp)
    );
    // Upstreams go unresolved: the agent fills each in from readiness.
    assert!(
        state
            .l4_routes
            .iter()
            .all(|r| r.upstreams[0].address.is_none())
    );
    assert!(crate::edge::has_scope(&w));

    // A route without a port allocated is never sent on a guess.
    let missing = crate::edge::scope_state(
        &EdgeNames::new(),
        &s,
        &w,
        &crate::edge::BasicUsers::new(),
        &std::collections::BTreeMap::new(),
        false,
        1,
    )
    .await;
    assert!(missing.unwrap_err().contains("no node port allocated"));

    // The node's edge without the module refuses each route by name; with it, none.
    let refused = crate::edge::l4_problems(&w, &[]);
    assert_eq!(refused.len(), 2);
    assert!(refused[0].contains("layer-4 route `amqp`"), "{refused:?}");
    assert_eq!(
        crate::edge::l4_problems(&w, &["rate_limit".to_owned()]).len(),
        2
    );
    assert!(crate::edge::l4_problems(&w, &["layer4".to_owned()]).is_empty());
    // Known-good control: a workload without layer-4 routes is never refused for them.
    assert!(crate::edge::l4_problems(&workload(&digest('1'), 1, "a"), &[]).is_empty());
}

/// Spec 040 decision 16: a job inside a replica reaches a node that says it runs them,
/// marked `exec`; a node that does not say so (an older agent, which would run it in a container
/// of its own) refuses the workload before anything is applied.
#[tokio::test]
async fn a_job_inside_a_replica_reaches_only_a_node_that_runs_them() {
    use ever_one_deploy_api::workload::{Job, JobMode};

    let (node, adapter, mut target) = setup();
    let mut desired = workload(&digest('a'), 1, "x");
    let mut flush = Job::new("flush", "web", vec!["bin/flush".into()]);
    flush.schedule = Some("@hourly".into());
    flush.mode = JobMode::Exec;
    desired.jobs.push(flush);
    let mut nightly = Job::new("nightly", "web", vec!["bin/report".into()]);
    nightly.schedule = Some("0 2 * * *".into());
    desired.jobs.push(nightly);
    let s = subject("res_exec_jobs");
    let refused = adapter
        .plan(
            &TargetCx::new(),
            &target,
            &desired,
            &Observed::absent(s.clone()),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, TargetError::Invalid(m) if m.contains("job `flush`: a job inside a replica")),
        "{refused:?}"
    );
    target.capabilities.jobs_exec_mode = true;
    deploy(&adapter, &target, &s, &desired, &key("exec-jobs-1")).await;
    let mut sent: Vec<(String, bool)> = node
        .jobs()
        .await
        .into_iter()
        .map(|j| (j.name, j.exec))
        .collect();
    sent.sort();
    assert_eq!(
        sent,
        [("flush".to_owned(), true), ("nightly".to_owned(), false)]
    );
}

/// The shop of A-H68-6 as the app kind compiles it (spec 089 / H68 decision 12): `workload` whose
/// worker (no port) is a helper only its app reaches, with a search helper that answers on a
/// port, so the app has a network of its own, named by the app.
fn shop(workload: &Workload) -> Workload {
    let mut w = serde_json::to_value(workload).unwrap();
    w["processes"][1]["reach"] = json!("app");
    w["processes"].as_array_mut().unwrap().push(json!({
        "name": "search",
        "image": { "registry": "ghcr.io", "repository": "acme/search", "digest": digest('9') },
        "ports": [{ "name": "http", "port": 7700 }],
        "reach": "app",
    }));
    w["app_network"] = json!("shop");
    serde_json::from_value(w).unwrap()
}

/// The database made for the shop (`shop-db`): one process on its port, which answers by the host
/// of its URL (`internal_host`, as the database kind sets it), on the shop's network too.
fn shop_db() -> Workload {
    serde_json::from_value(json!({
        "processes": [{
            "name": "postgres",
            "image": { "registry": "ghcr.io", "repository": "acme/postgres", "digest": digest('8') },
            "ports": [{ "name": "postgres", "port": 5432 }],
        }],
        "app_network": "shop",
        "app_host": "shop-db.production.internal",
        "internal_host": { "host": "shop-db.production.internal", "process": "postgres" },
    }))
    .unwrap()
}

/// Spec 089 / H68 decision 12: a ref's own instance of an app has an app network of its own, which
/// the database made for that instance names too, and neither answers there by the host the
/// environment's instance answers by (spec 026 / H05 decision 5a: a ref's instance answers on no
/// host). So two refs on one node share no app network and no host, and one ref's helper never
/// reaches the other's database.
#[test]
fn two_instances_of_an_app_share_no_app_network_and_no_host() {
    use std::collections::BTreeSet;

    let helped = shop(&workload(&digest('1'), 1, "a"));
    let db = shop_db();
    let environments = crate::compile::app_network(&subject("res_shop"), &helped)
        .unwrap()
        .name;
    let mut seen = BTreeSet::from([environments]);
    for (r, expected) in [
        ("pr:42", "ever-prj_1-env_prod.shop_pr-42"),
        ("pr:43", "ever-prj_1-env_prod.shop_pr-43"),
    ] {
        let app = subject("res_shop").with_instance(r);
        let made = subject("res_shop_db").with_instance(r);
        let own = crate::compile::app_network(&app, &helped).unwrap().name;
        assert_eq!(own, expected);
        assert!(
            ever_one_node_proto::runtime::app_of_network(&own, "prj_1", "env_prod").is_some(),
            "the node knows it for an app's network"
        );
        assert_eq!(
            crate::compile::app_network(&made, &db).map(|n| n.name),
            Some(own.clone()),
            "the instance and its database name one network"
        );
        assert!(seen.insert(own.clone()), "{own} is shared");
        for (at, w) in [(&app, &helped), (&made, &db)] {
            for spec in crate::compile::compile(at, w).unwrap() {
                assert!(
                    spec.app_aliases.is_empty() && spec.aliases.is_empty(),
                    "{r}: {} answers by a host",
                    spec.process
                );
                assert!(
                    spec.extra_networks.iter().all(|n| *n == own),
                    "{r}: {} joins {:?}",
                    spec.process,
                    spec.extra_networks
                );
            }
        }
    }
    assert_eq!(seen.len(), 3);
}

/// Spec 089 / H68 decision 12: on its app's network only the process that answers for the
/// resource (`internal_host.process`) answers by the resource's host: the app's primary process by
/// the app's host (its helpers are given it, `EVER_ONE_INTERNAL_HOST`, and reach it there alone),
/// a database's process by its URL's host, and never a second process with a port. A helper only
/// the app reaches answers by no host on any network, even one named for it.
#[test]
fn only_the_answering_process_answers_by_a_host_on_the_app_network() {
    use ever_one_deploy_api::workload::InternalHost;

    let names = |specs: &[ever_one_node_proto::runtime::ProcessSpec], process: &str| {
        let spec = specs.iter().find(|s| s.process == process).unwrap();
        (spec.aliases.clone(), spec.app_aliases.clone())
    };
    let host = "shop.production.internal".to_owned();
    let mut helped = shop(&workload(&digest('1'), 1, "a"));
    helped.internal_host = Some(InternalHost {
        host: host.clone(),
        process: "web".into(),
    });
    let specs = crate::compile::compile(&subject("res_shop"), &helped).unwrap();
    assert_eq!(
        names(&specs, "web"),
        (vec![host.clone()], vec![host.clone()])
    );
    assert_eq!(names(&specs, "worker"), (vec![], vec![]));
    // The helper has a host of its own on the app's network, its home: its bare name may be
    // another app's process on the environment's network, where the app's other processes are too.
    let by_host = (vec!["search.shop.production.internal".to_owned()], vec![]);
    assert_eq!(names(&specs, "search"), by_host);
    let preview = subject("res_shop").with_instance("pr:42");
    let specs = crate::compile::compile(&preview, &helped).unwrap();
    assert_eq!(names(&specs, "search"), by_host, "a ref's own helper");
    assert_eq!(names(&specs, "web"), (vec![], vec![]), "a ref's own app");
    helped.internal_host = Some(InternalHost {
        host: host.clone(),
        process: "search".into(),
    });
    let specs = crate::compile::compile(&subject("res_shop"), &helped).unwrap();
    for process in ["web", "worker"] {
        assert_eq!(names(&specs, process), (vec![], vec![]), "{process}");
    }
    assert_eq!(names(&specs, "search"), by_host);

    let mut db = serde_json::to_value(shop_db()).unwrap();
    db["processes"].as_array_mut().unwrap().push(json!({
        "name": "exporter",
        "image": { "registry": "ghcr.io", "repository": "acme/exporter", "digest": digest('7') },
        "ports": [{ "name": "metrics", "port": 9187 }],
    }));
    let db: Workload = serde_json::from_value(db).unwrap();
    let specs = crate::compile::compile(&subject("res_shop_db"), &db).unwrap();
    let url = "shop-db.production.internal".to_owned();
    assert_eq!(
        names(&specs, "postgres"),
        (vec![url.clone()], vec![url.clone()])
    );
    assert_eq!(names(&specs, "exporter"), (vec![], vec![]));
}

/// Spec 089 / H68 decision 12: joining its app's network never changes a process's definition
/// (the node connects its running containers instead), so every process keeps its template as its
/// definition; a helper with a port is on the app's network alone, every other process of the app
/// and the database made for it beside the environment's.
#[test]
fn a_process_beside_a_helper_keeps_its_definition() {
    use ever_one_deploy_api::workload_target::template_hash;

    let s = subject("res_shop");
    let plain = workload(&digest('1'), 1, "a");
    let helped = shop(&plain);
    let db = shop_db();
    let network = crate::compile::app_network(&s, &helped).unwrap();
    assert_eq!(network.name, "ever-prj_1-env_prod.shop");
    assert_eq!(network.labels["ever.app-network"], network.name);
    let db_subject = subject("res_shop_db");
    for (at, w) in [(&s, &plain), (&s, &helped), (&db_subject, &db)] {
        let specs = crate::compile::compile(at, w).unwrap();
        assert_eq!(specs.len(), w.processes.len());
        for spec in &specs {
            let p = w.processes.iter().find(|p| p.name == spec.process).unwrap();
            assert_eq!(spec.template.as_deref(), Some(template_hash(p).as_str()));
            assert!(!spec.labels(0, 1).contains_key("ever.app-network"));
            let joins = spec.networks();
            // The environment's network stays named, for an agent that predates `app_only`.
            assert_eq!(spec.network, "ever-prj_1-env_prod", "{}", p.name);
            assert_eq!(spec.app_only, p.name == "search", "{}", p.name);
            let expected: &[&str] = match (w.app_network.is_some(), p.name.as_str()) {
                (false, _) => &["ever-prj_1-env_prod"],
                (true, "search") => &["ever-prj_1-env_prod.shop"],
                (true, _) => &["ever-prj_1-env_prod", "ever-prj_1-env_prod.shop"],
            };
            assert_eq!(joins, expected, "{}", p.name);
            // The database answers on the app's network by its URL's host too; nothing else
            // has a name there besides its process's.
            let aliases: &[&str] = if p.name == "postgres" {
                &["shop-db.production.internal"]
            } else {
                &[]
            };
            assert_eq!(spec.app_aliases, aliases, "{}", p.name);
        }
    }
    assert_eq!(
        crate::compile::app_network(&db_subject, &db).map(|n| n.name),
        Some(network.name),
        "the app and its database name one network"
    );
    assert!(crate::compile::app_network(&s, &plain).is_none());
}

/// Spec 089 / H68 decision 12 and A-H68-6 on a server: the shop's search helper (a port) joins the
/// shop's network alone; the shop's other processes, its portless worker and its database join it
/// beside the environment's. So the shop's processes reach the helper, the helper and the worker
/// reach the database, and another app of the same environment shares no network with the helper
/// (networks are isolated, H05 decision 5), so it does not reach it. A helper added or removed
/// connects or disconnects the processes beside it where they run: their plan lines say so, "no
/// restart", and neither the app's web process nor its database is replaced (their containers
/// stay). The network goes once nothing joins it, and with the app and its database.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one story: two apps and a database, a helper added and removed, the app destroyed"
)]
async fn a_helper_is_reached_by_its_app_alone() {
    use std::collections::{BTreeMap, BTreeSet};

    use ever_one_runner_agent::engine::Engine as _;

    let (node, adapter, target) = setup();
    let cx = TargetCx::new();
    let (app, db, blog) = (
        subject("res_shop"),
        subject("res_shop_db"),
        subject("res_blog"),
    );
    let bare = workload(&digest('1'), 1, "a");
    let helped = shop(&bare);
    let mut lone_db = shop_db();
    lone_db.app_network = None;
    lone_db.app_host = None;
    let env = "ever-prj_1-env_prod".to_owned();
    let own = format!("{env}.shop");
    let both = BTreeSet::from([env.clone(), own.clone()]);
    // Where each process runs: its container's id, and the networks it is on.
    let running = || async {
        let containers = node.engine().containers().await.unwrap();
        let mut at = BTreeMap::new();
        for (name, s, process) in [
            ("shop", &app, "web"),
            ("shop", &app, "worker"),
            ("shop", &app, "search"),
            ("db", &db, "postgres"),
            ("blog", &blog, "web"),
            ("blog", &blog, "worker"),
        ] {
            if let Some(container) = node.engine().running(&s.key(), process) {
                let c = containers.iter().find(|c| c.name == container).unwrap();
                let on: BTreeSet<String> = c.networks.iter().cloned().collect();
                at.insert(format!("{name}/{process}"), (c.id.clone(), on));
            }
        }
        at
    };
    let networks = || async {
        node.engine()
            .networks()
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.name)
            .collect::<BTreeSet<_>>()
    };
    let joins = format!("joins `{own}`, no restart");
    let leaves = format!("leaves `{own}`, no restart");

    // The shop without a helper, its database, and the blog: all on their environment's network.
    deploy(&adapter, &target, &db, &lone_db, &key("reach-db-1")).await;
    deploy(&adapter, &target, &app, &bare, &key("reach-shop-1")).await;
    deploy(&adapter, &target, &blog, &bare, &key("reach-blog-1")).await;
    let before = running().await;
    assert_eq!(before["shop/web"].1, BTreeSet::from([env.clone()]));
    assert_eq!(before["db/postgres"].1, BTreeSet::from([env.clone()]));
    assert!(!networks().await.contains(&own));

    // A helper added: the processes beside it join the shop's network where they run.
    let now = look(&adapter, &target, &app).await;
    let plan = adapter.plan(&cx, &target, &helped, &now).await.unwrap();
    let web = plan.process("web").unwrap();
    assert_eq!(web.action, PlanAction::UpdateInPlace, "{plan:?}");
    assert_eq!(web.reasons, std::slice::from_ref(&joins));
    let worker = plan.process("worker").unwrap();
    assert_eq!(
        worker.action,
        PlanAction::Replace,
        "its own definition changed: {plan:?}"
    );
    assert!(
        worker.reasons.contains(&format!("joins `{own}`")),
        "{plan:?}"
    );
    assert_eq!(plan.process("search").unwrap().action, PlanAction::Create);
    let now_db = look(&adapter, &target, &db).await;
    let plan_db = adapter
        .plan(&cx, &target, &shop_db(), &now_db)
        .await
        .unwrap();
    let postgres = plan_db.process("postgres").unwrap();
    assert_eq!(postgres.action, PlanAction::UpdateInPlace, "{plan_db:?}");
    assert_eq!(postgres.reasons, std::slice::from_ref(&joins));
    assert!(!plan_db.is_disruptive(), "{plan_db:?}");
    let _ = node.engine().take_calls();
    deploy(&adapter, &target, &db, &shop_db(), &key("reach-db-2")).await;
    // The database joins by its process's name and by the host of the URL the app is given.
    let postgres = node.engine().running(&db.key(), "postgres").unwrap();
    let calls = node.engine().take_calls();
    assert!(
        calls.contains(&format!("connect {postgres} {own}")),
        "{calls:?}"
    );
    let names = ["postgres", "shop-db.production.internal"].map(str::to_owned);
    assert!(
        node.engine()
            .joined(&own)
            .contains(&(postgres, names.to_vec()))
    );
    deploy(&adapter, &target, &app, &helped, &key("reach-shop-2")).await;
    assert!(look(&adapter, &target, &app).await.converged(&helped));
    assert!(look(&adapter, &target, &blog).await.converged(&bare));
    let helped_at = running().await;
    for process in ["shop/web", "db/postgres"] {
        assert_eq!(
            helped_at[process].0, before[process].0,
            "{process} was replaced"
        );
    }
    let on = |process: &str| helped_at[process].1.clone();
    assert_eq!(on("shop/search"), BTreeSet::from([own.clone()]));
    assert_eq!(on("shop/web"), both);
    assert_eq!(on("shop/worker"), both, "a helper without a port");
    assert_eq!(on("db/postgres"), both, "the database made for it");
    assert_eq!(on("blog/web"), BTreeSet::from([env.clone()]));
    assert_eq!(on("blog/worker"), BTreeSet::from([env.clone()]));
    // Two containers reach each other exactly when they share a network.
    let reaches = |a: &str, b: &str| !on(a).is_disjoint(&on(b));
    assert!(reaches("shop/web", "shop/search"), "the app reaches it");
    assert!(reaches("shop/worker", "shop/search"));
    assert!(
        reaches("shop/search", "db/postgres"),
        "the helper reaches its database"
    );
    assert!(
        reaches("shop/worker", "db/postgres"),
        "the worker reaches its database"
    );
    assert!(reaches("shop/web", "db/postgres"));
    assert!(!reaches("blog/web", "shop/search"), "another app does not");
    assert!(!reaches("blog/worker", "shop/search"));
    assert!(
        reaches("blog/web", "shop/web"),
        "the control: the apps' own processes share their environment, as before"
    );
    assert!(networks().await.contains(&own));
    // Nothing changed: nothing to do.
    for (s, w) in [(&app, &helped), (&db, &shop_db())] {
        let now = look(&adapter, &target, s).await;
        let plan = adapter.plan(&cx, &target, w, &now).await.unwrap();
        assert!(plan.is_noop(), "{plan:?}");
    }

    // The helper removed: the processes beside it leave the shop's network where they run, and
    // the network goes once nothing joins it.
    let now = look(&adapter, &target, &app).await;
    let plan = adapter.plan(&cx, &target, &bare, &now).await.unwrap();
    let web = plan.process("web").unwrap();
    assert_eq!(web.action, PlanAction::UpdateInPlace, "{plan:?}");
    assert_eq!(web.reasons, std::slice::from_ref(&leaves));
    assert_eq!(plan.process("search").unwrap().action, PlanAction::Delete);
    deploy(&adapter, &target, &app, &bare, &key("reach-shop-3")).await;
    assert!(
        networks().await.contains(&own),
        "the database still joins it"
    );
    let now_db = look(&adapter, &target, &db).await;
    let plan_db = adapter.plan(&cx, &target, &lone_db, &now_db).await.unwrap();
    assert_eq!(plan_db.process("postgres").unwrap().reasons, [leaves]);
    deploy(&adapter, &target, &db, &lone_db, &key("reach-db-3")).await;
    let after = running().await;
    for process in ["shop/web", "db/postgres"] {
        assert_eq!(
            after[process].0, before[process].0,
            "{process} was replaced"
        );
        assert_eq!(after[process].1, BTreeSet::from([env.clone()]), "{process}");
    }
    assert!(!networks().await.contains(&own));

    // Decision 13: the app goes, its network stays while its database is on it, and goes with
    // the database; the environment's stays for the other app.
    deploy(&adapter, &target, &db, &shop_db(), &key("reach-db-4")).await;
    deploy(&adapter, &target, &app, &helped, &key("reach-shop-4")).await;
    adapter
        .destroy(&cx, &target, &app, key("reach-shop-gone"))
        .await
        .unwrap();
    assert!(
        networks().await.contains(&own),
        "the database is still on it"
    );
    adapter
        .destroy(&cx, &target, &db, key("reach-db-gone"))
        .await
        .unwrap();
    let left = networks().await;
    assert!(!left.contains(&own), "{left:?}");
    assert!(left.contains(&env), "{left:?}");
}

/// Spec 089 / H68 decision 12: the fake engine answers for the networks a container is on now, as
/// an engine does. On a network it joined after its create it has the names it joined by; on one
/// it is not on, or has left, it has no names and no address and cannot rejoin it.
#[tokio::test]
async fn the_fake_engine_answers_for_the_networks_a_container_is_on_now() {
    use ever_one_runner_agent::engine::Engine as _;

    let (node, adapter, target) = setup();
    let (app, db) = (subject("res_shop"), subject("res_shop_db"));
    let bare = workload(&digest('1'), 1, "a");
    let helped = shop(&bare);
    let mut lone_db = shop_db();
    lone_db.app_network = None;
    lone_db.app_host = None;
    let env = "ever-prj_1-env_prod".to_owned();
    let own = format!("{env}.shop");
    deploy(&adapter, &target, &db, &lone_db, &key("now-db-1")).await;
    deploy(&adapter, &target, &app, &bare, &key("now-shop-1")).await;
    deploy(&adapter, &target, &db, &shop_db(), &key("now-db-2")).await;
    deploy(&adapter, &target, &app, &helped, &key("now-shop-2")).await;
    let id = |s: &Subject, process: &str| {
        let name = node.engine().running(&s.key(), process).unwrap();
        let engine = node.engine();
        async move {
            engine
                .containers()
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.name == name)
                .unwrap()
                .id
        }
    };

    // Joined after its create: by its names there.
    let postgres = id(&db, "postgres").await;
    let there = node.engine().inspect(&postgres, &own).await.unwrap();
    assert_eq!(there.aliases, ["postgres", "shop-db.production.internal"]);
    assert!(there.ip.is_some());
    // Created on its app's network alone: nothing on the environment's.
    let search = id(&app, "search").await;
    let off = node.engine().inspect(&search, &env).await.unwrap();
    assert!(off.aliases.is_empty() && off.ip.is_none(), "{off:?}");
    assert!(
        node.engine()
            .rejoin(&search, &env, &["search".to_owned()])
            .await
            .is_err()
    );

    // Left: nothing there, and no rejoin; its own network is as it was.
    deploy(&adapter, &target, &app, &bare, &key("now-shop-3")).await;
    let web = id(&app, "web").await;
    let left = node.engine().inspect(&web, &own).await.unwrap();
    assert!(left.aliases.is_empty() && left.ip.is_none(), "{left:?}");
    assert!(
        node.engine()
            .rejoin(&web, &own, &["web".to_owned()])
            .await
            .is_err()
    );
    let home = node.engine().inspect(&web, &env).await.unwrap();
    assert!(home.aliases.contains(&"web".to_owned()) && home.ip.is_some());
}
