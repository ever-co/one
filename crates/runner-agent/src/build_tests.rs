use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_build_api::node::{Buildkit, EventsAsk, JobAnswer, PruneAsk, RunBuild};
use ever_one_build_api::{
    Attest, BuildEvent, BuildJob, CacheSpec, Checkout, FailureReason, GitAuth, ImageOutput,
    Limits as JobLimits, LogStream, Outcome, PruneScope, SecretsMode, Sensitive, Strategy, Trust,
};
use ever_one_core::WorkspaceId;
use ever_one_image_registry_api::{GrantSecret, Platform, RegistryGrant, RepoScope};
use ever_one_node_proto::command::{Command, ErrorCode, Outcome as Answer};

use super::*;
use crate::engine::FakeEngine;

fn image(name: &str, c: char) -> String {
    format!("{name}@sha256:{}", c.to_string().repeat(64))
}

fn kit() -> Buildkit {
    Buildkit {
        image: image("moby/buildkit:v0.27.1", 'b'),
    }
}

fn job(id: &str, timeout_secs: u32) -> BuildJob {
    BuildJob {
        build_id: id.into(),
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
        secrets: BTreeMap::from([("NPM_TOKEN".into(), Sensitive::new("npm-secret-value"))]),
        secrets_mode: SecretsMode::Mount,
        platforms: vec![Platform::linux("amd64")],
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
        limits: JobLimits {
            timeout_secs,
            ..JobLimits::default()
        },
        trust: Trust::Trusted,
        no_cache: false,
        debug: false,
        registry_cas: std::collections::BTreeMap::new(),
    }
}

fn ask(id: &str) -> RunBuild {
    RunBuild {
        build_id: id.into(),
        workspace: WorkspaceId::new(),
        timeout_secs: 600,
        lease: format!("lease-{id}"),
        client_image: image("ghcr.io/ever-co/ever-one-builder:0.1.0", 'c'),
        buildkit: kit(),
        capped: false,
    }
}

/// One, as the agent asks it for jobs: a build's job for its lease (`lease-<id>`), or a refusal.
#[derive(Default)]
struct One {
    refusals: std::sync::Mutex<BTreeMap<String, AskError>>,
    asked: std::sync::Mutex<Vec<serde_json::Value>>,
}

#[async_trait]
impl Asker for One {
    async fn ask(
        &self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, AskError> {
        assert_eq!(kind, node::JOB);
        self.asked.lock().unwrap().push(payload.clone());
        let id = payload["build_id"].as_str().unwrap().to_owned();
        if let Some(refusal) = self.refusals.lock().unwrap().remove(&id) {
            return Err(refusal);
        }
        assert_eq!(payload["lease"], format!("lease-{id}"));
        let mut job = if id == "bld_other" {
            job("bld_someone_else", 600)
        } else {
            job(&id, 600)
        };
        // `bld_ca…` builds push to a registry with a certificate authority of its own, `bld_cb…`
        // to another.
        // `bld_local…` builds are local mode's (decision 29): nothing pushed, one platform.
        if id.starts_with("bld_local") {
            job.outputs.clear();
            job.cache = ever_one_build_api::CacheSpec::default();
            job.platforms.truncate(1);
            job.local = Some(ever_one_build_api::LocalOutput {
                name: "ever.local/ws/shop/web".into(),
            });
        }
        if id.starts_with("bld_ca") {
            job.registry_cas
                .insert("registry.example.com:5000".into(), CA_A.into());
        } else if id.starts_with("bld_cb") {
            job.registry_cas
                .insert("other.example.com".into(), CA_B.into());
        }
        Ok(serde_json::to_value(JobAnswer { job }).unwrap())
    }
}

struct Node {
    engine: Arc<FakeEngine>,
    one: Arc<One>,
    builds: Arc<Builds>,
    dir: PathBuf,
}

fn node(cpus: u32) -> Node {
    let engine = Arc::new(FakeEngine::new());
    let one = Arc::new(One::default());
    let dir = std::env::temp_dir().join(format!("one-build-{}", ulid::Ulid::new()));
    let builds = Arc::new(
        Builds::new(
            engine.clone(),
            one.clone(),
            Layout::at(&dir),
            Host {
                cpus,
                memory_mib: 8192,
            },
        )
        .with_poll(Duration::from_millis(10)),
    );
    Node {
        engine,
        one,
        builds,
        dir,
    }
}

const CA_A: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
const CA_B: &str = "-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n";

/// Waits until the build has ended; its events.
async fn ended(builds: &Arc<Builds>, id: &str) -> EventPage {
    for _ in 0..6_000 {
        let page = builds
            .events(&EventsAsk {
                build_id: id.into(),
                after: 0,
            })
            .await
            .unwrap();
        if page.finished.is_some() {
            return page;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the build {id} did not end");
}

fn lines(page: &EventPage) -> Vec<String> {
    page.events
        .iter()
        .filter_map(|e| match &e.event {
            BuildEvent::Log { line, .. } => Some(line.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_client_is_not_root_and_keeps_its_credentials_on_a_tmpfs() {
    let n = node(4);
    n.builds.run(ask("bld_1")).await.unwrap();
    let client = n.engine.spec("ever-build-bld_1").unwrap();
    assert_eq!(client.user.as_deref(), Some("10001:10001"));
    assert_eq!(client.runtime.tmpfs.len(), 1);
    assert_eq!(client.runtime.tmpfs[0].path, SECRETS_DIR);
    // buildkitd's socket is the client's group's.
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert!(
        kitd.args
            .windows(2)
            .any(|w| w[0] == "--group" && w[1] == "10001")
    );
}

#[tokio::test]
async fn a_build_runs_in_its_client_beside_buildkitd_and_reports_through_its_log() {
    let n = node(4);
    let started = n.builds.run(ask("bld_1")).await.unwrap();
    assert!(!started.replay);
    // buildkitd: privileged, its state on the volume, its socket in the run directory, on the
    // build network; not managed, so the workload reconcile leaves it alone.
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert!(kitd.runtime.privileged);
    assert_eq!(kitd.network, NETWORK);
    assert_eq!(
        kitd.labels.get(LABEL_CAPPED).map(String::as_str),
        Some("false")
    );
    assert!(!kitd.labels.contains_key("ever.managed"));
    assert!(kitd.mounts.iter().any(|m| m.source == STATE_VOLUME));
    // The client: never privileged, never the engine's socket; the job read-only from /run.
    let client = n.engine.spec("ever-build-bld_1").unwrap();
    assert!(!client.runtime.privileged);
    assert_eq!(client.args, ["build-step"]);
    assert_eq!(client.restart, Restart::Never);
    assert!(
        client
            .mounts
            .iter()
            .all(|m| !m.source.contains("docker.sock"))
    );
    let job = client.mounts.iter().find(|m| m.target == JOB_DIR).unwrap();
    assert!(job.read_only);
    assert!(client.env.values().all(|v| !v.contains("npm-secret-value")));
    let written = std::fs::read(n.dir.join("jobs/bld_1").join(JOB_FILE)).unwrap();
    let back: BuildJob = serde_json::from_slice(&written).unwrap();
    assert_eq!(back.build_id, "bld_1");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(n.dir.join("jobs/bld_1").join(JOB_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let name = "ever-build-bld_1";
    n.engine.write_log(
        name,
        r#"{"type":"step","id":"s1","name":"RUN npm ci","status":"started"}"#,
        false,
    );
    n.engine
        .write_log(name, "npm notice using token npm-secret-value", true);
    let finished = serde_json::json!({ "type": "finished", "outcome": {
        "status": "failed", "reason": "build", "message": "RUN npm ci exited 1" } });
    n.engine.write_log(name, &finished.to_string(), false);
    n.engine.exit(name, 1);
    let page = ended(&n.builds, "bld_1").await;
    // Every line once, in order; a secret's value replaced by its name; the client's outcome.
    assert_eq!(
        lines(&page),
        [
            "starting",
            "listening on 8080",
            "npm notice using token [secret NPM_TOKEN]"
        ]
    );
    assert!(matches!(
        page.events[2].event,
        BuildEvent::Step { ref name, .. } if name == "RUN npm ci"
    ));
    assert!(page.events.iter().any(|e| matches!(
        &e.event,
        BuildEvent::Log {
            stream: LogStream::Stderr,
            ..
        }
    )));
    assert_eq!(
        page.finished,
        Some(Outcome::Failed {
            reason: FailureReason::Build,
            message: "RUN npm ci exited 1".into(),
        })
    );
    let seqs: Vec<u64> = page.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=5).collect::<Vec<_>>());
    // The client and its job are gone; buildkitd stays.
    for _ in 0..6_000 {
        if n.engine.spec(name).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(n.engine.spec(name).is_none());
    assert!(!n.dir.join("jobs/bld_1").exists());
    assert!(n.engine.spec(BUILDKITD).is_some());
    // A cursor past the end reads nothing new, with the outcome.
    let rest = n
        .builds
        .events(&EventsAsk {
            build_id: "bld_1".into(),
            after: 5,
        })
        .await
        .unwrap();
    assert_eq!(rest.events, [] as [ever_one_build_api::Sequenced; 0]);
    assert_eq!(rest.next, 5);
    assert!(rest.finished.is_some());
    let _ = std::fs::remove_dir_all(&n.dir);
}

/// Decision 29: a local build's success waits until its tarball is in the engine, and then names
/// the image by the engine's id; a tarball that does not load fails the build on the builder.
#[tokio::test]
async fn a_local_build_is_loaded_into_the_engine_before_it_succeeds() {
    let n = node(4);
    n.builds.run(ask("bld_local_1")).await.unwrap();
    let client = n.engine.spec("ever-build-bld_local_1").unwrap();
    let out = client.mounts.iter().find(|m| m.target == OUT_DIR).unwrap();
    assert!(!out.read_only);
    assert_eq!(client.env.get(ENV_OUT).map(String::as_str), Some(OUT_DIR));
    let folder = n.dir.join("out").join("bld_local_1");
    assert!(folder.is_dir());
    std::fs::write(folder.join(IMAGE_TAR), b"a tarball").unwrap();
    let digest = format!("sha256:{}", "a".repeat(64));
    let succeeded = serde_json::json!({ "type": "finished", "outcome": { "status": "succeeded",
        "images": [{ "repository": "ever.local/ws/shop/web", "digest": digest,
            "platforms": ["linux/amd64"], "tags": ["bld_local_1"] }] } });
    let name = "ever-build-bld_local_1";
    n.engine.write_log(name, &succeeded.to_string(), false);
    // Held while the client runs: no outcome before the image is loaded.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let early = n
        .builds
        .events(&EventsAsk {
            build_id: "bld_local_1".into(),
            after: 0,
        })
        .await
        .unwrap();
    assert!(early.finished.is_none(), "{early:?}");
    n.engine.exit(name, 0);
    let page = ended(&n.builds, "bld_local_1").await;
    let Some(Outcome::Succeeded { images }) = page.finished else {
        panic!("{page:?}");
    };
    assert_ne!(
        images[0].digest.to_string(),
        digest,
        "the engine's id names it"
    );
    assert!(
        n.engine
            .image_refs()
            .contains(&"ever.local/ws/shop/web:bld_local_1".to_owned())
    );
    assert!(
        n.engine
            .has_image(&format!("ever.local/ws/shop/web@{}", images[0].digest))
            .await
    );
    assert!(!folder.exists(), "the tarball goes with the build");

    // A success without its tarball: the builder's fault, said in words.
    n.builds.run(ask("bld_local_2")).await.unwrap();
    let name = "ever-build-bld_local_2";
    n.engine.write_log(name, &succeeded.to_string(), false);
    n.engine.exit(name, 0);
    let page = ended(&n.builds, "bld_local_2").await;
    assert!(
        matches!(&page.finished, Some(Outcome::Failed { reason: FailureReason::Builder, message })
            if message.contains("could not be loaded")),
        "{page:?}"
    );
}

#[tokio::test]
async fn a_build_runs_once_per_id_and_within_the_nodes_slots() {
    let n = node(2);
    assert_eq!(n.builds.fact()["slots"], 1);
    assert!(!n.builds.run(ask("bld_a")).await.unwrap().replay);
    assert!(n.builds.run(ask("bld_a")).await.unwrap().replay);
    let busy = n.builds.run(ask("bld_b")).await.unwrap_err();
    assert_eq!(busy.code, ErrorCode::BUSY);
    // A restarted agent finds the client and reads its log from the start.
    let again = Arc::new(Builds::new(
        n.engine.clone(),
        n.one.clone(),
        Layout::at(&n.dir),
        Host {
            cpus: 2,
            memory_mib: 8192,
        },
    ));
    assert!(again.run(ask("bld_a")).await.unwrap().replay);
    // The client's outcome ends the build before the client exits.
    n.engine.write_log(
        "ever-build-bld_a",
        r#"{"type":"finished","outcome":{"status":"canceled"}}"#,
        false,
    );
    let page = ended(&again, "bld_a").await;
    assert_eq!(lines(&page), ["starting", "listening on 8080"]);
    assert_eq!(page.finished, Some(Outcome::Canceled));
    n.engine.exit("ever-build-bld_a", 0);
    let _ = std::fs::remove_dir_all(&n.dir);
}

#[tokio::test]
async fn the_node_ends_builds_that_time_out_are_canceled_or_say_nothing() {
    let n = node(8);
    let mut short = ask("bld_t");
    short.timeout_secs = 1;
    n.builds.run(short).await.unwrap();
    assert_eq!(
        ended(&n.builds, "bld_t").await.finished,
        Some(Outcome::TimedOut)
    );

    n.builds.run(ask("bld_c")).await.unwrap();
    n.builds.cancel("bld_c").await.unwrap();
    assert_eq!(
        ended(&n.builds, "bld_c").await.finished,
        Some(Outcome::Canceled)
    );
    // Cancelling again, or a build nobody knows, changes nothing.
    n.builds.cancel("bld_c").await.unwrap();
    n.builds.cancel("bld_unknown").await.unwrap();

    n.builds.run(ask("bld_x")).await.unwrap();
    n.engine.exit("ever-build-bld_x", 137);
    assert_eq!(
        ended(&n.builds, "bld_x").await.finished,
        Some(Outcome::Failed {
            reason: FailureReason::Builder,
            message: "the build step ended (exit code 137) without an outcome".into(),
        })
    );
    let unknown = n
        .builds
        .events(&EventsAsk {
            build_id: "bld_nobody".into(),
            after: 0,
        })
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&n.dir);
}

#[tokio::test]
async fn images_not_by_digest_and_odd_ids_are_refused_before_anything_runs() {
    let n = node(4);
    let mut floating = ask("bld_f");
    floating.client_image = "ghcr.io/ever-co/ever-one-builder:latest".into();
    assert_eq!(
        n.builds.run(floating).await.unwrap_err().code,
        ErrorCode::INVALID
    );
    let mut kit_floating = ask("bld_k");
    kit_floating.buildkit.image = "moby/buildkit:latest".into();
    assert_eq!(
        n.builds.run(kit_floating).await.unwrap_err().code,
        ErrorCode::INVALID
    );
    for id in ["../etc", "bld-1", ""] {
        let mut odd = ask("bld_ok");
        odd.build_id = id.into();
        assert_eq!(
            n.builds.run(odd).await.unwrap_err().code,
            ErrorCode::INVALID
        );
    }
    let mut no_timeout = ask("bld_z");
    no_timeout.timeout_secs = 0;
    assert_eq!(
        n.builds.run(no_timeout).await.unwrap_err().code,
        ErrorCode::INVALID
    );
    assert!(
        n.engine
            .take_calls()
            .iter()
            .all(|c| !c.starts_with("create"))
    );
    assert!(n.one.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_job_comes_from_one_for_the_lease_or_the_build_does_not_start() {
    let n = node(8);
    n.builds.run(ask("bld_j")).await.unwrap();
    assert_eq!(
        n.one.asked.lock().unwrap()[0],
        serde_json::json!({ "build_id": "bld_j", "lease": "lease-bld_j" })
    );
    // build.run itself carries no secret: only the client's job file holds them.
    let payload = serde_json::to_string(&ask("bld_j")).unwrap();
    assert!(!payload.contains("secret"));
    for (id, refusal, code) in [
        (
            "bld_r",
            AskError::Refused {
                code: "forbidden".into(),
                message: "not this server".into(),
            },
            ErrorCode::FAILED,
        ),
        (
            "bld_n",
            AskError::NotAnswered(node::JOB.into()),
            ErrorCode::UNSUPPORTED,
        ),
        ("bld_w", AskError::Timeout, ErrorCode::BUSY),
    ] {
        n.one.refusals.lock().unwrap().insert(id.into(), refusal);
        assert_eq!(n.builds.run(ask(id)).await.unwrap_err().code, code, "{id}");
        assert!(n.engine.spec(&format!("ever-build-{id}")).is_none());
    }
    assert_eq!(
        n.builds.run(ask("bld_other")).await.unwrap_err().code,
        ErrorCode::INVALID
    );
    let _ = std::fs::remove_dir_all(&n.dir);
}

#[tokio::test]
async fn buildkitd_trusts_the_registries_certificate_authorities_and_never_drops_one_while_busy() {
    let n = node(8);
    // No certificate authority: no configuration at all.
    n.builds.run(ask("bld_1")).await.unwrap();
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert!(!kitd.args.contains(&"--config".to_owned()));
    assert!(!kitd.labels.contains_key(LABEL_CAS));
    n.engine.exit("ever-build-bld_1", 0);
    ended(&n.builds, "bld_1").await;
    // A registry's certificate authority: buildkitd is made again (idle) with a configuration
    // naming it, read-only.
    n.builds.run(ask("bld_ca1")).await.unwrap();
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert!(
        kitd.args
            .windows(2)
            .any(|w| w[0] == "--config" && w[1] == "/etc/buildkit/buildkitd.toml")
    );
    let label = kitd.labels.get(LABEL_CAS).cloned().unwrap();
    let mount = kitd.mounts.iter().find(|m| m.target == CONFIG_DIR).unwrap();
    assert!(mount.read_only);
    let config = n.dir.join("buildkit-config");
    let toml = std::fs::read_to_string(config.join("buildkitd.toml")).unwrap();
    assert!(
        toml.contains(
            "[registry.\"registry.example.com:5000\"]\n  ca = [\"/etc/buildkit/certs/registry.example.com_5000/ca.pem\"]"
        ),
        "{toml}"
    );
    assert_eq!(
        std::fs::read_to_string(config.join("certs/registry.example.com_5000/ca.pem")).unwrap(),
        CA_A
    );
    // While it builds: the same authority is trusted already; another one waits (`busy`), and
    // nothing changes.
    n.builds.run(ask("bld_ca2")).await.unwrap();
    let refused = n.builds.run(ask("bld_cb1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::BUSY);
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert_eq!(kitd.labels.get(LABEL_CAS), Some(&label));
    // A build that needs none runs on it.
    n.builds.run(ask("bld_2")).await.unwrap();
    for id in ["bld_ca1", "bld_ca2", "bld_2"] {
        n.engine.exit(&format!("ever-build-{id}"), 0);
        ended(&n.builds, id).await;
    }
    // Idle: it is made again trusting both.
    let mut again = ask("bld_cb2");
    again.lease = "lease-bld_cb2".into();
    n.builds.run(again).await.unwrap();
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert_ne!(kitd.labels.get(LABEL_CAS), Some(&label));
    let toml = std::fs::read_to_string(config.join("buildkitd.toml")).unwrap();
    assert!(toml.contains("registry.example.com:5000") && toml.contains("other.example.com"));
    let _ = std::fs::remove_dir_all(&n.dir);
}

#[tokio::test]
async fn buildkitd_follows_the_image_and_cap_one_asks_for_while_idle() {
    let n = node(4);
    let mut capped = ask("bld_1");
    capped.capped = true;
    n.builds.run(capped).await.unwrap();
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert_eq!(
        kitd.labels.get(LABEL_CAPPED).map(String::as_str),
        Some("true")
    );
    assert_eq!(kitd.limits.cpu_millis, 2000);
    assert_eq!(kitd.limits.memory_mib, 4096);
    // While a build runs, a new image waits: the running buildkitd serves the next build too.
    let mut newer = ask("bld_2");
    newer.buildkit.image = image("moby/buildkit:v0.28.0", 'd');
    n.builds.run(newer.clone()).await.unwrap();
    assert_eq!(n.engine.spec(BUILDKITD).unwrap().image, kit().image);
    for id in ["ever-build-bld_1", "ever-build-bld_2"] {
        n.engine.exit(id, 0);
    }
    ended(&n.builds, "bld_1").await;
    ended(&n.builds, "bld_2").await;
    newer.build_id = "bld_3".into();
    newer.lease = "lease-bld_3".into();
    n.builds.run(newer.clone()).await.unwrap();
    let kitd = n.engine.spec(BUILDKITD).unwrap();
    assert_eq!(kitd.image, newer.buildkit.image);
    assert_eq!(
        kitd.labels.get(LABEL_CAPPED).map(String::as_str),
        Some("false")
    );
    assert_eq!(kitd.limits, Limits::default());
    let _ = std::fs::remove_dir_all(&n.dir);
}

#[tokio::test]
async fn a_prune_runs_in_a_client_and_reports_what_it_freed() {
    let n = node(4);
    let prune = PruneAsk {
        scope: PruneScope::Policy,
        client_image: ask("x").client_image,
        buildkit: kit(),
    };
    let builds = n.builds.clone();
    let running = tokio::spawn(async move { builds.prune(&prune).await });
    let mut name = None;
    for _ in 0..12_000 {
        name = n
            .engine
            .take_calls()
            .iter()
            .find_map(|c| c.strip_prefix("start ever-build-prune-").map(str::to_owned));
        if name.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let name = format!("ever-build-prune-{}", name.unwrap());
    assert_eq!(n.engine.spec(&name).unwrap().args[1], "prune");
    n.engine.write_log(&name, r#"{"freed_bytes":4096}"#, false);
    n.engine.exit(&name, 0);
    let report = running.await.unwrap().unwrap();
    assert_eq!(report.freed_bytes, 4096);
    assert!(n.engine.spec(&name).is_none());
    // Not while a build runs.
    n.builds.run(ask("bld_p")).await.unwrap();
    let busy = n
        .builds
        .prune(&PruneAsk {
            scope: PruneScope::Policy,
            client_image: ask("x").client_image,
            buildkit: kit(),
        })
        .await
        .unwrap_err();
    assert_eq!(busy.code, ErrorCode::BUSY);
    let _ = std::fs::remove_dir_all(&n.dir);
}

#[test]
fn a_page_holds_at_most_its_events_and_the_outcome_only_at_the_end() {
    let mut kept = Kept::default();
    for i in 0..(node::PAGE_EVENTS + 10) {
        kept.events.push(BuildEvent::Log {
            stream: LogStream::Stdout,
            line: format!("line {i}"),
        });
    }
    kept.events.push(BuildEvent::Finished {
        outcome: Outcome::Canceled,
    });
    kept.finished = Some(Outcome::Canceled);
    let first = page(&kept, 0);
    assert_eq!(first.events.len(), node::PAGE_EVENTS);
    assert_eq!(first.next, node::PAGE_EVENTS as u64);
    assert!(first.finished.is_none());
    let last = page(&kept, first.next);
    assert_eq!(last.events.len(), 11);
    assert_eq!(last.finished, Some(Outcome::Canceled));
    // A few long lines fill a page by bytes first.
    let mut long = Kept::default();
    for _ in 0..100 {
        long.events.push(BuildEvent::Log {
            stream: LogStream::Stdout,
            line: "x".repeat(node::LINE_MAX),
        });
    }
    assert_eq!(
        page(&long, 0).events.len(),
        node::PAGE_BYTES / node::LINE_MAX
    );
}

#[test]
fn slots_and_caps_follow_the_node() {
    let host = |cpus, memory_mib| Host { cpus, memory_mib };
    assert_eq!(host(1, 1024).slots(), 1);
    assert_eq!(host(6, 1024).slots(), 3);
    assert_eq!(host(64, 1024).slots(), 8);
    assert_eq!(host(2, 1024).capped().memory_mib, 1024);
    assert_eq!(host(2, 16_384).capped().memory_mib, 8192);
    assert_eq!(host(2, 16_384).capped().cpu_millis, 1000);
    let fact = host(4, 8192).fact();
    assert_eq!(fact["engine"], "buildkit");
    assert_eq!(fact["slots"], 2);
}

#[tokio::test]
async fn the_handlers_answer_in_the_node_protocol() {
    let n = node(4);
    let names: Vec<&str> = handlers(&n.builds).iter().map(|(name, _)| *name).collect();
    assert_eq!(names, node::COMMANDS);
    assert_eq!(
        ever_one_node_proto::command::owner_of(node::RUN),
        Some("H11")
    );
    let command = |name: &str, payload: serde_json::Value| Command {
        id: "cmd_1".into(),
        key: format!("k-{name}"),
        name: name.into(),
        payload,
        expires_at_ms: None,
        principal: None,
        plan: None,
        sig: None,
    };
    let run = BuildRun(n.builds.clone())
        .handle(&command(
            node::RUN,
            serde_json::to_value(ask("bld_h")).unwrap(),
        ))
        .await;
    assert!(matches!(run, Answer::Ok { ref value } if value["build_id"] == "bld_h"));
    let odd = BuildEvents(n.builds.clone())
        .handle(&command(node::EVENTS, serde_json::json!({ "nope": 1 })))
        .await;
    assert!(matches!(odd, Answer::Error { ref code, .. } if code.as_str() == ErrorCode::INVALID));
    let cancel = BuildCancel(n.builds.clone())
        .handle(&command(
            node::CANCEL,
            serde_json::json!({ "build_id": "bld_h" }),
        ))
        .await;
    assert!(matches!(cancel, Answer::Ok { .. }));
    let _ = std::fs::remove_dir_all(&n.dir);
}

/// An agent inside another process keeps its build files under a scratch directory of its own,
/// gone with its builds.
#[test]
fn a_scratch_layout_goes_with_its_builds() {
    let builds = Builds::new(
        Arc::new(FakeEngine::new()),
        Arc::new(One::default()),
        Layout::on_node(),
        Host {
            cpus: 1,
            memory_mib: 1024,
        },
    )
    .with_scratch_layout();
    let dir = builds.layout.dir.clone();
    assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
    std::fs::create_dir_all(builds.layout.job_dir("bld_1")).unwrap();
    std::fs::write(builds.layout.job_dir("bld_1").join("context.tar"), "x").unwrap();
    drop(builds);
    assert!(!dir.exists(), "{} is left", dir.display());
}

/// The engine probe leaves out the containers labelled as builds label theirs, and their events are
/// no change, so a build is not inventoried as found then gone.
#[test]
fn the_engine_probe_leaves_out_what_builds_label() {
    assert_eq!(LABEL, ever_one_probe_engine::BUILD_LABEL);
}
