//! The executor conformance suite (spec 032 / H11 A-H11-2) against a real Kubernetes
//! API server: the kube-sandbox (`tools/kube-sandbox/up.sh`). Skipped with a notice unless
//! `KUBE_SANDBOX_ENV` names a sandbox's `sandbox.env`.
//!
//! Every build is a real pod in `ever-builds`: rootless `BuildKit` (the executor's pinned image)
//! as its native sidecar, and in the step's place the sandbox's stand-in
//! (`tools/build-standin`), which plays the script each job carries (a build argument): log
//! lines, a `pushed` event and the outcome, as `ever-one build-step` prints them. So the suite
//! proves the pod's lifecycle, the job's Secret, events by cursor, cancel and failures on a real
//! cluster; a real `ever-one-builder` build in it waits for that image in the sandbox.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "a test: a sandbox that does not answer fails it; no sandbox is said on stderr"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_build_api::conformance::{JobKind, ScriptedBuilder};
use ever_one_build_api::{
    Assignment, Attest, BuildEvent, BuildExecutor, BuildJob, BuiltImage, CacheSpec, Checkout,
    FailureReason, GitAuth, ImageOutput, Limits, Outcome, SecretsMode, Strategy, Trust,
};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_image_registry_api::{Digest, GrantSecret, Platform, RegistryGrant, RepoScope};
use ever_one_k8s_apply::Client;
use ever_one_k8s_apply::attached::{AttachedClusters, BUILDS_NAMESPACE, ClusterClients};
use ever_one_plugin_builder_kubernetes::{BUILDKIT_ROOTLESS_IMAGE, Images, KubeExecutor};
use serde_json::json;

/// The sandbox's cluster, as the scheduler would name it.
const TARGET: &str = "tgt_kube_sandbox";
/// Where the stand-in says it pushed.
const REPOSITORY: &str = "conformance/kube-builds";

fn sandbox() -> Option<BTreeMap<String, String>> {
    let Ok(path) = std::env::var("KUBE_SANDBOX_ENV") else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox (tools/kube-sandbox/up.sh)");
        return None;
    };
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    Some(
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.trim_matches('"').to_owned()))
            .collect(),
    )
}

/// The sandbox's API server with its admin account (the published access is the `kubernetes`
/// plugin's to check; here the executor's requests are).
fn client(env: &BTreeMap<String, String>) -> Client {
    let ca = std::fs::read(&env["KUBE_SANDBOX_CA_FILE"]).unwrap();
    let token = std::fs::read_to_string(&env["KUBE_SANDBOX_TOKEN_FILE"]).unwrap();
    let http = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(&ca).unwrap())
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    Client::new(http, env["KUBE_SANDBOX_API_SERVER"].clone(), token.trim())
}

/// The sandbox as the one attached cluster.
struct Sandbox(Client);

#[async_trait]
impl ClusterClients for Sandbox {
    async fn client(&self, target: &str) -> Result<Client, String> {
        (target == TARGET)
            .then(|| self.0.clone())
            .ok_or_else(|| format!("no cluster is attached as target `{target}`"))
    }
}

struct Host {
    executor: Arc<KubeExecutor>,
    registry: String,
}

fn next() -> u32 {
    static N: AtomicU32 = AtomicU32::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

/// What the stand-in prints for `kind`, as a script.
fn script(kind: JobKind, tag: &str) -> String {
    let digest: Digest = format!("sha256:{}", "a".repeat(64)).parse().unwrap();
    let line = |event: &BuildEvent| serde_json::to_string(event).unwrap();
    let pushed = line(&BuildEvent::Pushed {
        repository: REPOSITORY.into(),
        digest: digest.clone(),
        platform: None,
    });
    let succeeded = line(&BuildEvent::Finished {
        outcome: Outcome::Succeeded {
            images: vec![BuiltImage {
                repository: REPOSITORY.into(),
                digest,
                platforms: vec![Platform::linux("amd64")],
                tags: vec![tag.to_owned()],
                sbom: None,
            }],
        },
    });
    let failed = line(&BuildEvent::Finished {
        outcome: Outcome::Failed {
            reason: FailureReason::Build,
            message: "RUN false exited 1".into(),
        },
    });
    match kind {
        JobKind::Quick => format!("echo building\necho '{pushed}'\necho '{succeeded}'\n"),
        JobKind::Slow => {
            format!("echo building\nsleep 300\necho '{pushed}'\necho '{succeeded}'\n")
        }
        JobKind::Failing => format!("echo building\necho 'RUN false'\necho '{failed}'\n"),
    }
}

#[async_trait]
impl ScriptedBuilder for Host {
    fn executor(&self) -> Arc<dyn BuildExecutor> {
        self.executor.clone()
    }

    fn assignment(&self) -> Assignment {
        Assignment {
            builder: Some(TARGET.into()),
            slot: 0,
            target_fallback: false,
        }
    }

    async fn job(&self, kind: JobKind) -> Result<BuildJob, String> {
        let n = next();
        let id = format!(
            "bld_01JKUBESANDBOX{:011}",
            u64::from(n) + u64::from(std::process::id()) * 1000
        );
        let tag = format!("bld-{n}");
        let script = base64::engine::general_purpose::STANDARD.encode(script(kind, &tag));
        Ok(BuildJob {
            build_id: id,
            workspace: WorkspaceId::new(),
            strategy: Strategy::Dockerfile,
            checkout: Checkout::Git {
                url: "https://git.example.com/acme/shop.git".into(),
                commit: "0123456789abcdef0123456789abcdef01234567".into(),
                depth: Some(1),
                submodules: false,
                lfs: false,
                auth: GitAuth::None,
            },
            root_dir: ".".into(),
            context: ".".into(),
            dockerfile: Some("Dockerfile".into()),
            dockerfile_inline: None,
            detect: None,
            buildpacks: None,
            target: None,
            args: BTreeMap::from([("EVER_STANDIN_SCRIPT".to_owned(), script)]),
            secrets: BTreeMap::new(),
            secrets_mode: SecretsMode::Mount,
            platforms: vec![Platform::linux("amd64")],
            cache: CacheSpec::default(),
            outputs: vec![ImageOutput {
                repository: REPOSITORY.into(),
                tags: vec![tag],
                grant: RegistryGrant {
                    registry: self.registry.clone(),
                    username: "bld".into(),
                    secret: GrantSecret::Token("sandbox".into()),
                    scopes: vec![RepoScope::push(REPOSITORY)],
                    expires_at: time::OffsetDateTime::now_utc() + time::Duration::minutes(30),
                },
            }],
            local: None,
            attest: Attest::default(),
            limits: Limits {
                timeout_secs: 900,
                ..Limits::default()
            },
            trust: Trust::Trusted,
            no_cache: false,
            debug: false,
            registry_cas: BTreeMap::new(),
        })
    }

    fn patience(&self) -> Duration {
        // A first pod pulls rootless BuildKit onto the node.
        Duration::from_secs(600)
    }
}

/// The executor over the sandbox, its namespace there (the published access holds it).
async fn host() -> Option<Host> {
    let env = sandbox()?;
    let standin = env
        .get("KUBE_SANDBOX_BUILD_STANDIN_IMAGE")
        .cloned()
        .expect("sandbox.env names KUBE_SANDBOX_BUILD_STANDIN_IMAGE (a current up.sh)");
    let admin = client(&env);
    admin
        .apply(
            &format!("/api/v1/namespaces/{BUILDS_NAMESPACE}"),
            &json!({
                "apiVersion": "v1",
                "kind": "Namespace",
                "metadata": { "name": BUILDS_NAMESPACE, "labels": { "one.ever.co/managed": "true" } },
            }),
        )
        .await
        .unwrap();
    let clusters = AttachedClusters::new();
    clusters.set(Arc::new(Sandbox(admin))).unwrap();
    let executor = KubeExecutor::new(
        TargetDirectory::new(),
        clusters,
        Images {
            client: Some(standin),
            buildkit: BUILDKIT_ROOTLESS_IMAGE.into(),
        },
        4,
    );
    Some(Host {
        executor: Arc::new(executor),
        registry: env["KUBE_SANDBOX_REGISTRY"].clone(),
    })
}

ever_one_build_api::build_executor_conformance!(host());
