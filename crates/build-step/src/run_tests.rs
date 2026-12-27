use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_build_api::{
    BuildEvent, Checkout, FailureReason, GitAuth, LogStream, Outcome, PruneScope, Sensitive,
    StepStatus,
};
use ever_one_core::WorkspaceId;
use serde_json::json;

use super::{Place, Stream, Tools, build, prune, without_credentials};
use crate::source::GitRun;
use crate::test_job::job;

const INDEX: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const STEP: &str = "sha256:aaaaaaaaaaaa1111111111111111111111111111111111111111111111111111";

/// One `buildctl` run: its arguments and its added variables.
type Call = (Vec<String>, Vec<(String, String)>);

/// `git` that writes the commit's files, and `buildctl` that plays a recorded run.
struct Script {
    files: Vec<(&'static str, &'static str)>,
    /// Fails `git` runs whose arguments hold this.
    git_fails: Option<&'static str>,
    /// `buildctl`'s lines and whether it succeeds; the metadata it leaves.
    lines: Vec<(Stream, String)>,
    ok: bool,
    metadata: Option<String>,
    /// The files of the image a check build leaves (`type=oci`).
    image: Vec<(&'static str, &'static str)>,
    /// A `buildpacks` build's lifecycle leaves its report (`type=local`).
    report: bool,
    gits: Mutex<Vec<GitRun>>,
    buildctls: Mutex<Vec<Call>>,
}

impl Script {
    fn new() -> Self {
        Self {
            files: vec![("apps/web/Dockerfile", "FROM scratch\n")],
            git_fails: None,
            lines: vec![
                (
                    Stream::Stderr,
                    json!({ "vertexes": [{ "digest": STEP, "name": "[1/1] COPY . /", "started": "2026-11-16T03:00:00Z" }] })
                        .to_string(),
                ),
                (
                    Stream::Stderr,
                    json!({ "logs": [{ "vertex": STEP, "stream": 1, "data": base64::engine::general_purpose::STANDARD.encode("copied\n"), "timestamp": "2026-11-16T03:00:00Z" }] })
                        .to_string(),
                ),
                (
                    Stream::Stderr,
                    json!({ "vertexes": [{ "digest": STEP, "name": "[1/1] COPY . /", "started": "2026-11-16T03:00:00Z", "completed": "2026-11-16T03:00:01Z" }] })
                        .to_string(),
                ),
            ],
            ok: true,
            image: vec![("app/index.js", "console.log('hi')
")],
            metadata: Some(json!({ "containerimage.digest": INDEX, "image.name": "x" }).to_string()),
            report: true,
            gits: Mutex::new(Vec::new()),
            buildctls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Tools for Script {
    async fn git(&self, run: &GitRun) -> Result<(), String> {
        self.gits.lock().unwrap().push(run.clone());
        if let Some(word) = self.git_fails
            && run.args.iter().any(|a| a.contains(word))
        {
            return Err(format!("fatal: {word} refused"));
        }
        if run.args.iter().any(|a| a == "checkout") {
            let dir = PathBuf::from(&run.args[1]);
            for (path, text) in &self.files {
                let file = dir.join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
        }
        Ok(())
    }

    async fn buildctl(
        &self,
        args: &[String],
        env: &[(String, Sensitive)],
        line: &mut (dyn for<'a> FnMut(Stream, &'a str) + Send),
    ) -> Result<bool, String> {
        self.buildctls.lock().unwrap().push((
            args.to_vec(),
            env.iter()
                .map(|(k, v)| (k.clone(), v.expose().to_owned()))
                .collect(),
        ));
        for (stream, text) in &self.lines {
            line(*stream, text);
        }
        if let Some(dest) = args
            .iter()
            .find_map(|a| a.strip_prefix("type=oci,dest="))
            .and_then(|a| a.strip_suffix(",tar=false"))
        {
            crate::scan::test_layout(std::path::Path::new(dest), &[], &self.image);
            return Ok(self.ok);
        }
        if let Some(dest) = args.iter().find_map(|a| a.strip_prefix("type=local,dest=")) {
            let dest = PathBuf::from(dest);
            let sbom = dest.join("sbom/paketo-buildpacks_node-engine/node");
            std::fs::create_dir_all(&sbom).unwrap();
            std::fs::write(
                sbom.join("sbom.spdx.json"),
                json!({ "spdxVersion": "SPDX-2.3", "packages": [{ "name": "node", "licenseDeclared": "MIT" }] })
                    .to_string(),
            )
            .unwrap();
            if self.report {
                std::fs::write(
                    dest.join("report.toml"),
                    format!("[image]\n  tags = []\n  digest = \"{INDEX}\"\n"),
                )
                .unwrap();
            }
            return Ok(self.ok);
        }
        if let (Some(meta), Some(at)) = (
            &self.metadata,
            args.iter().position(|a| a == "--metadata-file"),
        ) {
            std::fs::write(&args[at + 1], meta).unwrap();
        }
        Ok(self.ok)
    }
}

fn place(name: &str) -> Place {
    let root =
        std::env::temp_dir().join(format!("ever-build-step-run-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    Place {
        work: root.join("work"),
        secrets: root.join("secrets"),
        buildkit: "unix:///run/buildkit/buildkitd.sock".into(),
        out: root.join("out"),
    }
}

fn outcome(events: &[BuildEvent]) -> Outcome {
    match events.last() {
        Some(BuildEvent::Finished { outcome }) => outcome.clone(),
        other => panic!("the last event is not the outcome: {other:?}"),
    }
}

#[tokio::test]
async fn a_buildpacks_build_reports_what_its_lifecycle_pushed() {
    let tools = Script::new();
    let place = place("cnb");
    let mut job = job();
    job.strategy = ever_one_build_api::Strategy::Buildpacks;
    job.buildpacks = Some(ever_one_build_api::BuildpacksSpec {
        builder: ever_one_build_api::DEFAULT_CNB_BUILDER.into(),
    });
    job.platforms.truncate(1);
    // The registry is not there: what was pushed is reported without its read-back.
    job.outputs[0].grant.registry = "127.0.0.1:9".into();
    job.registry_cas.insert(
        "127.0.0.1:9".into(),
        "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n".into(),
    );
    let mut events = Vec::new();
    let result = build(&job, &place, &tools, &mut events).await;
    let Outcome::Succeeded { images } = &result else {
        panic!("{result:?}: {events:?}");
    };
    assert_eq!(images[0].digest.to_string(), INDEX);
    assert_eq!(images[0].platforms, job.platforms);
    let sbom = images[0].sbom.clone().unwrap();
    assert_eq!((sbom.packages, sbom.licences.get("MIT")), (1, Some(&1)));
    let calls = tools.buildctls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "one run: the lifecycle pushes");
    let line = calls[0].0.join(" ");
    assert!(line.contains(&format!(
        "id=ever-registry,src={}",
        place.secrets.join("docker").join("config.json").display()
    )));
    assert!(line.contains(&format!(
        "id=ever-cas,src={}",
        place.work.join("cas").join("registries.pem").display()
    )));
    assert!(!line.contains("push=true"));
    let written =
        std::fs::read_to_string(place.work.join("dockerfile").join("Dockerfile")).unwrap();
    assert!(written.contains("/cnb/lifecycle/creator"), "{written}");
    assert!(written.contains("SSL_CERT_DIR"));
    // The lifecycle's folder and the credentials are gone with the build.
    assert!(!place.work.join("cnb").exists());
    assert!(!place.secrets.join("docker").exists());

    // A lifecycle that leaves no report: the step's fault, said in words.
    let mut silent = Script::new();
    silent.report = false;
    let place = self::place("cnb-silent");
    let mut events = Vec::new();
    let result = build(&job, &place, &silent, &mut events).await;
    assert!(
        matches!(&result, Outcome::Failed { reason: FailureReason::Builder, message } if message.contains("no report")),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_local_build_leaves_a_tarball_for_the_agent_and_reads_nothing_back() {
    let tools = Script::new();
    let place = place("local");
    let mut job = job();
    job.outputs.clear();
    job.cache = ever_one_build_api::CacheSpec::default();
    job.platforms.truncate(1);
    job.local = Some(ever_one_build_api::LocalOutput {
        name: "ever.local/ws/shop/web".into(),
    });
    let mut events = Vec::new();
    let result = build(&job, &place, &tools, &mut events).await;
    let Outcome::Succeeded { images } = &result else {
        panic!("{result:?}: {events:?}");
    };
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].repository, "ws/shop/web");
    assert_eq!(images[0].digest.to_string(), INDEX);
    assert_eq!(images[0].tags, [job.build_id.clone()]);
    assert_eq!(images[0].sbom, None);
    let calls = tools.buildctls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let line = calls[0].0.join(" ");
    assert!(
        line.contains(&format!(
            "dest={}",
            place.out.join(crate::IMAGE_TAR).display()
        )),
        "{line}"
    );
    assert!(!line.contains("push=true"));
    assert!(
        place.out.is_dir(),
        "the output folder is there for the tarball"
    );
    // No `pushed` event: nothing went to a registry.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, BuildEvent::Pushed { .. }))
    );
}

#[tokio::test]
async fn a_build_checks_out_builds_and_reports_what_it_pushed() {
    let tools = Script::new();
    let place = place("ok");
    let mut job = job();
    job.checkout = Checkout::Git {
        url: "https://git.example.com/acme/shop.git".into(),
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        depth: Some(1),
        submodules: false,
        lfs: false,
        auth: GitAuth::Header {
            name: "Authorization".into(),
            value: Sensitive::new("Basic Y2xvbmU="),
        },
    };
    job.secrets
        .insert("NPM_TOKEN".into(), Sensitive::new("npm-value"));
    // The registry is not there: what was pushed is reported without its read-back.
    job.outputs[0].grant.registry = "127.0.0.1:9".into();
    let mut events = Vec::new();
    let result = build(&job, &place, &tools, &mut events).await;
    let Outcome::Succeeded { images } = &result else {
        panic!("{result:?}: {events:?}");
    };
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].digest.to_string(), INDEX);
    assert_eq!(images[0].platforms, job.platforms);
    assert_eq!(images[0].tags, job.outputs[0].tags);
    assert_eq!(images[0].sbom, None);
    assert_eq!(outcome(&events), result);
    // The fallback fetch did not run: the commit was served.
    let gits = tools.gits.lock().unwrap();
    assert_eq!(gits.len(), 4);
    assert!(
        gits.iter()
            .all(|g| !g.args.join(" ").contains("refs/heads"))
    );
    // With a secret: the check build, then the push.
    let calls = tools.buildctls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].0.iter().any(|a| a.starts_with("type=oci,dest=")));
    assert!(calls[1].0.iter().any(|a| a.contains("push=true")));
    let (args, env) = calls[0].clone();
    let line = args.join(" ");
    assert!(line.contains(&format!(
        "context={}",
        place.work.join("src").join("apps/web").display()
    )));
    assert!(!line.contains("npm-value") && !line.contains("Y2xvbmU="));
    assert!(env.contains(&("EVER_BUILD_SECRET_0".into(), "npm-value".into())));
    let docker = env
        .iter()
        .find(|(k, _)| k == "DOCKER_CONFIG")
        .unwrap()
        .1
        .clone();
    assert_eq!(PathBuf::from(&docker), place.secrets.join("docker"));
    // The credentials are gone with the build.
    assert!(!place.secrets.join("docker").exists());
    let kinds: Vec<String> = events
        .iter()
        .map(|e| match e {
            BuildEvent::Log { stream, line } => format!("log {stream:?} {line}"),
            BuildEvent::Step { status, .. } => format!("step {status:?}"),
            BuildEvent::Pushed { platform, .. } => format!("pushed {platform:?}"),
            BuildEvent::Finished { .. } => "finished".into(),
        })
        .collect();
    assert_eq!(
        kinds[0],
        "log Stdout checking out https://git.example.com/acme/shop.git at 0123456789ab"
    );
    assert!(kinds.contains(&"step Started".to_owned()));
    assert!(kinds.contains(&"log Stdout copied".to_owned()));
    assert!(kinds.contains(&"step Done".to_owned()));
    assert!(kinds.iter().any(|k| k.contains("could not be read back")));
    assert!(kinds.contains(&"pushed None".to_owned()));
    assert!(matches!(
        events.iter().find(|e| matches!(e, BuildEvent::Step { .. })),
        Some(BuildEvent::Step {
            status: StepStatus::Started,
            ..
        })
    ));
    let _ = std::fs::remove_dir_all(place.work.parent().unwrap());
}

#[tokio::test]
async fn failures_say_whose_they_are() {
    // A commit the server does not serve by id is fetched by branches; a refused clone is the
    // checkout's.
    let mut tools = Script::new();
    tools.git_fails = Some("0123456789abcdef0123456789abcdef01234567");
    let place_a = place("checkout");
    let mut events = Vec::new();
    let result = build(&job(), &place_a, &tools, &mut events).await;
    assert!(
        matches!(&result, Outcome::Failed { reason: FailureReason::Checkout, message } if message.starts_with("git checkout: fatal")),
        "{result:?}"
    );
    assert!(
        tools
            .gits
            .lock()
            .unwrap()
            .iter()
            .any(|g| g.args.join(" ").contains("refs/heads"))
    );
    // No Dockerfile where the job says.
    let mut tools = Script::new();
    tools.files = vec![("README.md", "# shop\n")];
    let mut events = Vec::new();
    let result = build(&job(), &place("nofile"), &tools, &mut events).await;
    assert!(
        matches!(
            &result,
            Outcome::Failed {
                reason: FailureReason::Build,
                ..
            }
        ),
        "{result:?}"
    );
    assert!(tools.buildctls.lock().unwrap().is_empty());
    // A failed step is the build's, with BuildKit's words.
    let mut tools = Script::new();
    tools.ok = false;
    tools.metadata = None;
    tools.lines.push((
        Stream::Stderr,
        json!({ "vertexes": [{ "digest": "sha256:bbbbbbbbbbbb2222222222222222222222222222222222222222222222222222", "name": "[2/2] RUN make", "started": "2026-11-16T03:00:01Z", "completed": "2026-11-16T03:00:02Z", "error": "exit code: 2" }] })
            .to_string(),
    ));
    tools.lines.push((
        Stream::Stderr,
        "error: failed to solve: exit code: 2".into(),
    ));
    let mut events = Vec::new();
    let result = build(&job(), &place("step"), &tools, &mut events).await;
    assert_eq!(
        result,
        Outcome::Failed {
            reason: FailureReason::Build,
            message: "[2/2] RUN make: exit code: 2".into()
        }
    );
    assert!(events.iter().any(|e| matches!(e, BuildEvent::Log { stream: LogStream::Stderr, line } if line.starts_with("error: failed to solve"))));
    // Succeeded without a digest is the step's fault.
    let mut tools = Script::new();
    tools.metadata = Some("{}".into());
    let result = build(&job(), &place("nodigest"), &tools, &mut Vec::new()).await;
    assert!(
        matches!(
            &result,
            Outcome::Failed {
                reason: FailureReason::Builder,
                ..
            }
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_secret_in_the_image_fails_the_build_before_any_push() {
    let mut tools = Script::new();
    tools.image = vec![
        (
            "app/index.js",
            "ok
",
        ),
        (
            "app/.env",
            "NPM_TOKEN=npm-secret-value
",
        ),
    ];
    let mut leaky = job();
    leaky
        .secrets
        .insert("NPM_TOKEN".into(), Sensitive::new("npm-secret-value"));
    let place = place("leak");
    let mut events = Vec::new();
    let result = build(&leaky, &place, &tools, &mut events).await;
    let Outcome::Failed { reason, message } = &result else {
        panic!("{result:?}");
    };
    assert_eq!(*reason, FailureReason::SecretLeak);
    assert!(
        message.contains("`NPM_TOKEN`") && message.contains("/app/.env"),
        "{message}"
    );
    assert!(!message.contains("npm-secret-value"));
    // Nothing was pushed, and the image's folder is gone.
    assert_eq!(tools.buildctls.lock().unwrap().len(), 1);
    assert!(!place.work.join("oci").exists());
    assert!(events.iter().any(|e| matches!(e, BuildEvent::Log { line, .. } if line == "checking the image for the build's secrets")));
    // Without secrets there is nothing to check: one build, pushed.
    let tools = Script::new();
    build(&job(), &place, &tools, &mut Vec::new()).await;
    assert_eq!(tools.buildctls.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(place.work.parent().unwrap());
}

#[tokio::test]
async fn prune_adds_up_what_buildctl_freed() {
    let mut tools = Script::new();
    tools.lines = vec![
        (
            Stream::Stdout,
            json!({ "id": "a", "size": 1000 }).to_string(),
        ),
        (Stream::Stdout, json!({ "id": "b", "size": 24 }).to_string()),
        (Stream::Stderr, "some warning".into()),
    ];
    let report = prune(
        &PruneScope::Workspace {
            workspace: WorkspaceId::new(),
        },
        "unix:///s",
        &tools,
    )
    .await
    .unwrap();
    assert_eq!(report.freed_bytes, 1024);
    prune(&PruneScope::Policy, "unix:///s", &tools)
        .await
        .unwrap();
    {
        let calls = tools.buildctls.lock().unwrap();
        assert!(calls[0].0.contains(&"--all".to_owned()));
        assert!(
            calls[1]
                .0
                .join(" ")
                .contains("--keep-duration 336h --keep-storage 20000")
        );
        assert!(!calls[1].0.contains(&"--all".to_owned()));
    }
    tools_fail().await;
}

async fn tools_fail() {
    let mut tools = Script::new();
    tools.ok = false;
    tools.lines.clear();
    assert!(
        prune(&PruneScope::Policy, "unix:///s", &tools)
            .await
            .is_err()
    );
}

#[test]
fn a_url_is_shown_without_its_credentials() {
    assert_eq!(
        without_credentials("https://user:pw@git.example.com/acme/shop.git"),
        "https://git.example.com/acme/shop.git"
    );
    assert_eq!(
        without_credentials("git@git.example.com:acme/shop.git"),
        "git.example.com:acme/shop.git"
    );
}
