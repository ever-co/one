//! The executor against the API server stand-in, and the builders it offers.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_build_api::{
    Assignment, Attest, BuildExecutor, BuildHandle, BuildJob, BuilderTier, CacheSpec, Checkout,
    ExecutorError, FailureReason, GitAuth, ImageOutput, Limits, Outcome, PruneScope, SecretsMode,
    Sensitive, Strategy, Trust,
};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::{TargetDirectory, TargetHealth, TargetKind, TargetRow};
use ever_one_image_registry_api::{GrantSecret, Platform, RegistryGrant, RepoScope};
use ever_one_k8s_apply::Client;
use ever_one_k8s_apply::attached::{AttachedClusters, ClusterClients};
use ever_one_k8s_apply::testing::FakeApiServer;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use super::{
    BUILDKIT_ROOTLESS_IMAGE, DEFAULT_SLOTS, Images, KIND, KubeExecutor, Settings, builder_of, pod,
};

const BUILD: &str = "bld_01JC0000000000000000000001";
const POD: &str = "/api/v1/namespaces/ever-builds/pods/ever-build-bld-01jc0000000000000000000001";

fn client_image() -> String {
    format!("ghcr.io/ever-co/ever-one-builder@sha256:{}", "c".repeat(64))
}

fn job() -> BuildJob {
    BuildJob {
        build_id: BUILD.into(),
        workspace: WorkspaceId::new(),
        strategy: Strategy::Dockerfile,
        checkout: Checkout::Git {
            url: "https://git.example.com/acme/shop.git".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            depth: Some(1),
            submodules: false,
            lfs: false,
            auth: GitAuth::Header {
                name: "Authorization".into(),
                value: Sensitive::new("clone-secret"),
            },
        },
        root_dir: ".".into(),
        context: ".".into(),
        dockerfile: Some("Dockerfile".into()),
        dockerfile_inline: None,
        detect: None,
        buildpacks: None,
        target: None,
        args: BTreeMap::new(),
        secrets: BTreeMap::new(),
        secrets_mode: SecretsMode::Mount,
        platforms: vec![Platform::linux("arm64")],
        cache: CacheSpec::default(),
        outputs: vec![ImageOutput {
            repository: "acme/shop/web".into(),
            tags: vec!["sha-0123456789ab".into()],
            grant: RegistryGrant {
                registry: "registry.example.com".into(),
                username: "bld".into(),
                secret: GrantSecret::Token("push-secret".into()),
                scopes: vec![RepoScope::push("acme/shop/web")],
                expires_at: time::OffsetDateTime::now_utc() + time::Duration::minutes(5),
            },
        }],
        local: None,
        attest: Attest::default(),
        limits: Limits {
            timeout_secs: 900,
            cpus: Some(2),
            memory_mib: Some(4096),
            ..Limits::default()
        },
        trust: Trust::Trusted,
        no_cache: false,
        debug: false,
        registry_cas: BTreeMap::new(),
    }
}

/// The stand-in as the one attached cluster, `tgt_k8s`.
struct One(String);

#[async_trait]
impl ClusterClients for One {
    async fn client(&self, target: &str) -> Result<Client, String> {
        if target == "tgt_k8s" {
            Ok(Client::new(reqwest::Client::new(), self.0.clone(), "tok"))
        } else {
            Err(format!("no cluster is attached as target `{target}`"))
        }
    }
}

async fn executor(fake: &FakeApiServer) -> KubeExecutor {
    let base = fake.serve().await;
    let clusters = AttachedClusters::new();
    clusters.set(Arc::new(One(base))).unwrap();
    KubeExecutor::new(
        TargetDirectory::new(),
        clusters,
        Images {
            client: Some(client_image()),
            buildkit: BUILDKIT_ROOTLESS_IMAGE.into(),
        },
        DEFAULT_SLOTS,
    )
}

fn on() -> Assignment {
    Assignment {
        builder: Some("tgt_k8s".into()),
        slot: 0,
        target_fallback: false,
    }
}

/// The requests a test looks at: without the start's sweep of ended pods (a list of them).
fn without_sweep(
    calls: Vec<ever_one_k8s_apply::testing::Recorded>,
) -> Vec<ever_one_k8s_apply::testing::Recorded> {
    calls
        .into_iter()
        .filter(|c| !(c.method == Method::GET && c.path == "/api/v1/namespaces/ever-builds/pods"))
        .collect()
}

fn handle() -> BuildHandle {
    BuildHandle {
        executor: KIND.into(),
        id: BUILD.into(),
        builder: Some("tgt_k8s".into()),
    }
}

#[test]
fn a_cluster_marked_for_builds_on_a_recent_version_is_offered() {
    let mut row = TargetRow::new("tgt_k8s", TargetKind::Kubernetes, "prod");
    row.capabilities.arch = vec!["x86_64".into(), "arm64".into()];
    row.capabilities.kubernetes_version = Some("v1.31.4".into());
    row.health = TargetHealth::Healthy;
    assert!(builder_of(&row, 4).is_none(), "not marked for builds");
    row.labels.insert("ever.role".into(), "builder".into());
    let b = builder_of(&row, 4).unwrap();
    assert_eq!((b.executor.as_str(), b.tier), (KIND, BuilderTier::Cluster));
    assert_eq!(b.arch, ["amd64", "arm64"]);
    assert_eq!(b.slots, 4);
    assert!(!b.isolated);
    row.labels
        .insert("ever.untrusted-builds".into(), "true".into());
    assert!(builder_of(&row, 0).unwrap().isolated);
    assert_eq!(builder_of(&row, 0).unwrap().slots, 1);
    row.capabilities.kubernetes_version = Some("v1.28.9".into());
    assert!(
        builder_of(&row, 4).is_none(),
        "no native sidecars before 1.29"
    );
    row.capabilities.kubernetes_version = Some("v1.29.0".into());
    row.health = TargetHealth::Unreachable;
    assert!(builder_of(&row, 4).is_none());
    let mut node = row.clone();
    node.kind = TargetKind::Node;
    node.health = TargetHealth::Healthy;
    assert!(builder_of(&node, 4).is_none());
}

#[test]
fn images_are_pinned_and_the_environment_comes_first() {
    let settings = Settings {
        client_image: Some(client_image()),
        ..Settings::default()
    };
    let images = Images::of(&settings, None, None).unwrap();
    assert_eq!(images.client, Some(client_image()));
    assert_eq!(images.buildkit, BUILDKIT_ROOTLESS_IMAGE);
    let env = format!("registry.example.com/builder@sha256:{}", "d".repeat(64));
    assert_eq!(
        Images::of(&settings, Some(env.clone()), None)
            .unwrap()
            .client,
        Some(env)
    );
    assert!(
        Images::of(&settings, None, Some("moby/buildkit:rootless".into()))
            .unwrap_err()
            .contains("not pinned")
    );
}

#[test]
fn the_pod_runs_rootless_buildkit_beside_the_step_with_no_token_and_a_deadline() {
    let job = job();
    let p = pod::pod(
        &job,
        "ever-builds",
        &client_image(),
        BUILDKIT_ROOTLESS_IMAGE,
    );
    let spec = &p["spec"];
    assert_eq!(
        p["metadata"]["name"],
        "ever-build-bld-01jc0000000000000000000001"
    );
    assert_eq!(p["metadata"]["labels"]["ever.build"], BUILD);
    assert_eq!(spec["automountServiceAccountToken"], false);
    assert_eq!(spec["activeDeadlineSeconds"], 900);
    assert_eq!(spec["restartPolicy"], "Never");
    assert_eq!(spec["nodeSelector"]["kubernetes.io/arch"], "arm64");
    let kit = &spec["initContainers"][0];
    assert_eq!(kit["restartPolicy"], "Always", "a native sidecar");
    assert_eq!(kit["image"], BUILDKIT_ROOTLESS_IMAGE);
    assert_eq!(kit["securityContext"]["runAsUser"], 1000);
    assert_eq!(
        kit["securityContext"]["seccompProfile"]["type"],
        "Unconfined"
    );
    assert_eq!(
        kit["resources"]["limits"],
        json!({ "cpu": "2", "memory": "4096Mi" })
    );
    assert!(kit["args"].to_string().contains("tcp://127.0.0.1:1234"));
    let step = &spec["containers"][0];
    assert_eq!(step["name"], "step");
    assert_eq!(step["image"], client_image());
    assert_eq!(step["args"], json!(["build-step"]));
    assert_eq!(step["securityContext"]["runAsUser"], 10_001);
    assert_eq!(step["securityContext"]["allowPrivilegeEscalation"], false);
    assert_eq!(
        step["securityContext"]["capabilities"]["drop"],
        json!(["ALL"])
    );
    assert!(
        step["env"]
            .to_string()
            .contains("\"value\":\"/run/ever/build/job.json\"")
    );
    assert_eq!(
        spec["volumes"][0]["secret"]["secretName"],
        "ever-build-bld-01jc0000000000000000000001"
    );
    assert_eq!(spec["volumes"][1]["emptyDir"]["medium"], "Memory");
    assert!(
        !p.to_string().contains("clone-secret"),
        "no credential in the pod"
    );
    let secret = pod::secret(&job, "ever-builds", "uid-1").unwrap();
    assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], "uid-1");
    let inside: BuildJob =
        serde_json::from_str(secret["stringData"]["job.json"].as_str().unwrap()).unwrap();
    assert_eq!(inside, job);
}

#[tokio::test]
async fn start_creates_the_pod_then_its_secret_and_a_second_start_is_the_same_build() {
    let fake = FakeApiServer::new();
    fake.answer_with(|r| {
        (r.method == Method::POST && r.path.ends_with("/pods")).then(|| {
            (
                StatusCode::CREATED,
                json!({ "metadata": { "uid": "uid-1" } }),
            )
        })
    });
    let exec = executor(&fake).await;
    let started = exec.start(job(), &on(), "key-1").await.unwrap();
    assert_eq!(
        (started.executor.as_str(), started.id.as_str()),
        (KIND, BUILD)
    );
    assert_eq!(started.builder.as_deref(), Some("tgt_k8s"));
    let calls = without_sweep(fake.take());
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].path, "/api/v1/namespaces/ever-builds/pods");
    assert_eq!(calls[0].json()["kind"], "Pod");
    assert_eq!(calls[1].path, "/api/v1/namespaces/ever-builds/secrets");
    assert_eq!(
        calls[1].json()["metadata"]["ownerReferences"][0]["uid"],
        "uid-1"
    );
    assert_eq!(calls[0].authorization.as_deref(), Some("Bearer tok"));

    // The pod is there already: the same build, its uid read back, its Secret made if missing.
    fake.answer_with(|r| match (r.method.clone(), r.path.as_str()) {
        (Method::POST, p) if p.ends_with("/pods") => Some((StatusCode::CONFLICT, json!({}))),
        (Method::GET, p) if p == POD => {
            Some((StatusCode::OK, json!({ "metadata": { "uid": "uid-1" } })))
        }
        (Method::POST, _) => Some((StatusCode::CONFLICT, json!({}))),
        _ => None,
    });
    exec.start(job(), &on(), "key-1").await.unwrap();
    let calls = without_sweep(fake.take());
    assert_eq!(calls.len(), 3);
    assert_eq!(
        (calls[1].method.clone(), calls[1].path.as_str()),
        (Method::GET, POD)
    );
}

#[tokio::test]
async fn a_cluster_that_refuses_or_is_not_attached_says_why() {
    let fake = FakeApiServer::new();
    fake.answer_with(|_| {
        Some((
            StatusCode::FORBIDDEN,
            json!({ "message": "pods is forbidden: cannot create resource \"pods\"" }),
        ))
    });
    let exec = executor(&fake).await;
    match exec.start(job(), &on(), "k").await {
        Err(ExecutorError::Unavailable(why)) => {
            assert!(why.contains("apply the published access"), "{why}");
            assert!(why.contains("cannot create resource"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    let elsewhere = Assignment {
        builder: Some("tgt_other".into()),
        ..on()
    };
    assert!(matches!(
        exec.start(job(), &elsewhere, "k").await,
        Err(ExecutorError::Unavailable(why)) if why.contains("tgt_other")
    ));
    let mut bad = job();
    bad.build_id = "nope".into();
    assert!(matches!(
        exec.start(bad, &on(), "k").await,
        Err(ExecutorError::Invalid(_))
    ));
}

fn finished_line() -> String {
    json!({ "type": "finished", "outcome": { "status": "succeeded", "images": [] } }).to_string()
}

#[tokio::test]
async fn events_are_the_steps_lines_numbered_and_its_outcome_ends_the_build() {
    let fake = FakeApiServer::new();
    let exec = executor(&fake).await;
    // The step has not started: no events yet.
    fake.answer_with(|r| {
        if r.path == POD {
            Some((StatusCode::OK, json!({ "status": { "phase": "Pending" } })))
        } else if r.path.ends_with("/log") {
            Some((
                StatusCode::BAD_REQUEST,
                json!({ "message": "container \"step\" is waiting to start" }),
            ))
        } else {
            None
        }
    });
    let page = exec.events(&handle(), 0).await.unwrap();
    assert!(page.events.is_empty() && page.finished.is_none());
    assert_eq!(page.next, 0);
    // Two log lines, then the outcome.
    let log = format!("cloning\nbuilding\n{}\n", finished_line());
    fake.answer_with(move |r| {
        if r.path == POD {
            Some((
                StatusCode::OK,
                json!({ "status": { "phase": "Succeeded" } }),
            ))
        } else if r.path.ends_with("/log") {
            assert!(
                r.query
                    .as_deref()
                    .unwrap_or_default()
                    .contains("container=step")
            );
            Some((StatusCode::OK, Value::String(log.clone())))
        } else {
            None
        }
    });
    let all = exec.events(&handle(), 0).await.unwrap();
    assert_eq!(all.events.len(), 3);
    assert_eq!(all.next, 3);
    assert!(
        matches!(all.finished, Some(Outcome::Succeeded { .. })),
        "{all:?}"
    );
    let rest = exec.events(&handle(), 2).await.unwrap();
    assert_eq!(rest.events.len(), 1);
    assert_eq!(rest.events[0].seq, 3);
    let none = exec.events(&handle(), 3).await.unwrap();
    assert_eq!(none.events, Vec::<ever_one_build_api::Sequenced>::new());
    assert_eq!(none.next, 3);
}

#[tokio::test]
async fn a_pod_that_ends_without_an_outcome_failed_on_the_builder_or_timed_out() {
    let fake = FakeApiServer::new();
    let exec = executor(&fake).await;
    for (status, expect_timeout) in [
        (
            json!({ "phase": "Failed", "reason": "DeadlineExceeded" }),
            true,
        ),
        (json!({ "phase": "Failed", "message": "OOMKilled" }), false),
    ] {
        let status = status.clone();
        fake.answer_with(move |r| {
            if r.path == POD {
                Some((StatusCode::OK, json!({ "status": status.clone() })))
            } else if r.path.ends_with("/log") {
                Some((StatusCode::OK, Value::String("building\n".into())))
            } else {
                None
            }
        });
        let page = exec.events(&handle(), 0).await.unwrap();
        assert_eq!(page.events.len(), 2, "the line, then the outcome");
        match page.finished {
            Some(Outcome::TimedOut) => assert!(expect_timeout),
            Some(Outcome::Failed {
                reason: FailureReason::Builder,
                message,
            }) => {
                assert!(!expect_timeout);
                assert!(message.contains("OOMKilled"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn cancel_deletes_the_pod_and_its_absence_then_reads_as_canceled() {
    let fake = FakeApiServer::new();
    fake.answer_with(|r| {
        (r.method == Method::GET && r.path == POD).then(|| (StatusCode::NOT_FOUND, json!({})))
    });
    let exec = executor(&fake).await;
    // A pod that is gone without a cancel: no build the cluster knows (the build program fails
    // it); nor is one on no cluster.
    assert!(matches!(
        exec.events(&handle(), 0).await,
        Err(ExecutorError::NotFound(why)) if why.contains("no pod")
    ));
    let nowhere = BuildHandle {
        builder: None,
        ..handle()
    };
    assert!(matches!(
        exec.events(&nowhere, 0).await,
        Err(ExecutorError::NotFound(_))
    ));
    let _ = fake.take();
    exec.cancel(&handle()).await.unwrap();
    let calls = fake.take();
    let deleted: Vec<&str> = calls
        .iter()
        .filter(|c| c.method == Method::DELETE)
        .map(|c| c.path.as_str())
        .collect();
    assert_eq!(
        deleted,
        [
            POD,
            "/api/v1/namespaces/ever-builds/secrets/ever-build-bld-01jc0000000000000000000001"
        ]
    );
    let page = exec.events(&handle(), 0).await.unwrap();
    assert_eq!(page.finished, Some(Outcome::Canceled));
    // Nothing to prune: the cache is the registry's.
    let report = exec
        .prune_cache(&PruneScope::Workspace {
            workspace: WorkspaceId::new(),
        })
        .await
        .unwrap();
    assert_eq!(report.freed_bytes, 0);
}

/// A canceled build has ended at once, though its pod still terminates; the delete's grace is
/// short.
#[tokio::test]
async fn a_canceled_build_ends_while_its_pod_still_terminates() {
    let fake = FakeApiServer::new();
    fake.answer_with(|r| {
        if r.method == Method::GET && r.path == POD {
            Some((
                StatusCode::OK,
                json!({ "metadata": { "deletionTimestamp": "2026-11-23T12:00:00Z" },
                        "status": { "phase": "Running" } }),
            ))
        } else if r.path.ends_with("/log") {
            Some((StatusCode::OK, Value::String("building\n".into())))
        } else {
            None
        }
    });
    let exec = executor(&fake).await;
    exec.cancel(&handle()).await.unwrap();
    let deletes: Vec<_> = fake
        .take()
        .into_iter()
        .filter(|c| c.method == Method::DELETE)
        .collect();
    assert!(
        deletes
            .iter()
            .all(|c| c.query.as_deref() == Some("gracePeriodSeconds=5"))
    );
    let page = exec.events(&handle(), 0).await.unwrap();
    assert_eq!(page.finished, Some(Outcome::Canceled));
    assert_eq!(page.events.len(), 2, "its line, then the cancel");
}

/// An ended build's pod stays for its events, then a later start removes it.
#[tokio::test]
async fn a_start_removes_the_build_pods_that_ended_long_ago() {
    let fake = FakeApiServer::new();
    let long_ago = (time::OffsetDateTime::now_utc() - time::Duration::hours(4))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    fake.answer_with(move |r| match (r.method.clone(), r.path.as_str()) {
        (Method::GET, "/api/v1/namespaces/ever-builds/pods") => Some((
            StatusCode::OK,
            json!({ "kind": "PodList", "metadata": {}, "items": [
                { "metadata": { "name": "ever-build-old", "creationTimestamp": long_ago },
                  "status": { "phase": "Succeeded" } },
                { "metadata": { "name": "ever-build-recent", "creationTimestamp": now },
                  "status": { "phase": "Failed" } },
                { "metadata": { "name": "ever-build-running", "creationTimestamp": long_ago },
                  "status": { "phase": "Running" } },
            ] }),
        )),
        (Method::POST, p) if p.ends_with("/pods") => Some((
            StatusCode::CREATED,
            json!({ "metadata": { "uid": "uid-1" } }),
        )),
        _ => None,
    });
    let exec = executor(&fake).await;
    exec.start(job(), &on(), "k").await.unwrap();
    let deleted: Vec<String> = fake
        .take()
        .into_iter()
        .filter(|c| c.method == Method::DELETE)
        .map(|c| c.path)
        .collect();
    assert_eq!(
        deleted,
        ["/api/v1/namespaces/ever-builds/pods/ever-build-old"]
    );
}

#[tokio::test]
async fn without_a_builder_image_nothing_is_offered_or_started() {
    let exec = KubeExecutor::new(
        TargetDirectory::new(),
        AttachedClusters::new(),
        Images {
            client: None,
            buildkit: BUILDKIT_ROOTLESS_IMAGE.into(),
        },
        DEFAULT_SLOTS,
    );
    assert_eq!(
        exec.builders(WorkspaceId::new()).await.unwrap(),
        Vec::<ever_one_build_api::BuilderInfo>::new()
    );
    assert!(matches!(
        exec.start(job(), &on(), "k").await,
        Err(ExecutorError::Unsupported(_))
    ));
}
