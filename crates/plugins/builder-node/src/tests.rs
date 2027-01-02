use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ever_one_build_api::{
    Attest, BuildEvent, CacheSpec, Checkout, GitAuth, ImageOutput, Limits, LogStream, Outcome,
    SecretsMode, Sensitive, Sequenced, Strategy, Trust,
};
use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::{
    AgentChannel, AgentRole, BuildCapability, Capabilities, ListedTarget, SingleUseToken,
    TargetDraft, TargetRegistrar,
};
use ever_one_image_registry_api::{GrantSecret, Platform, RegistryGrant, RepoScope};
use serde_json::json;

use ever_one_build_api::node::JobAnswer;

use super::*;

type Answerer = dyn Fn(&str, &Value) -> Result<Value, AgentCallError> + Send + Sync;

/// An agent that answers from a script and keeps what it was sent.
struct Agent {
    answer: Box<Answerer>,
    sent: Mutex<Vec<(String, Value, String)>>,
}

impl Agent {
    fn new(
        answer: impl Fn(&str, &Value) -> Result<Value, AgentCallError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            answer: Box::new(answer),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn sent(&self) -> Vec<(String, Value, String)> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentChannel for Agent {
    fn connected(&self) -> bool {
        true
    }

    async fn call(
        &self,
        _command: &str,
        _payload: Value,
        _key: IdempotencyKey,
    ) -> Result<Value, TargetError> {
        Err(TargetError::Invalid(
            "the executor keeps the agent's codes".into(),
        ))
    }

    async fn call_for(
        &self,
        command: &str,
        payload: Value,
        key: IdempotencyKey,
        _cx: &CallContext,
    ) -> Result<Value, AgentCallError> {
        self.sent
            .lock()
            .unwrap()
            .push((command.into(), payload.clone(), key.as_str().into()));
        (self.answer)(command, &payload)
    }
}

/// A target registry of nodes, each linked to `agent` or not.
struct Nodes {
    rows: Vec<ListedTarget>,
    agent: Arc<Agent>,
}

#[async_trait]
impl TargetRegistrar for Nodes {
    async fn create(&self, _draft: TargetDraft) -> Result<String, OneError> {
        Err(OneError::invalid("not here"))
    }

    async fn remove(&self, _target: &str) -> Result<(), OneError> {
        Ok(())
    }

    async fn issue_agent_enrollment(
        &self,
        _target: &str,
        _role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        Err(OneError::invalid("not here"))
    }

    async fn link(&self, target: &str) -> Result<Option<AgentLink>, OneError> {
        Ok(self
            .rows
            .iter()
            .find(|t| t.row.id == target && t.linked)
            .map(|_| self.agent.clone() as AgentLink))
    }

    async fn resolve(&self, target: &str) -> Result<Option<TargetRow>, OneError> {
        Ok(self
            .rows
            .iter()
            .find(|t| t.row.id == target)
            .map(|t| t.row.clone()))
    }

    async fn list(
        &self,
        _workspace: WorkspaceId,
        kind: Option<TargetKind>,
    ) -> Result<Vec<ListedTarget>, OneError> {
        assert_eq!(kind, Some(TargetKind::Node));
        Ok(self.rows.clone())
    }
}

fn node(id: &str, builder: bool, build: bool, linked: bool) -> ListedTarget {
    let mut row = TargetRow::new(id, TargetKind::Node, id);
    row.config = json!({ "server_id": format!("srv_{id}") });
    if builder {
        row.labels.insert("ever.role".into(), "builder".into());
    }
    row.capabilities = Capabilities {
        build: build.then(|| BuildCapability {
            engine: "buildkit".into(),
            arch: vec!["x86_64".into()],
            slots: 3,
            rootless: false,
            cache_gib: 20,
        }),
        ..Capabilities::default()
    };
    ListedTarget { row, linked }
}

fn pinned(name: &str, c: char) -> String {
    format!("{name}@sha256:{}", c.to_string().repeat(64))
}

fn executor(agent: Arc<Agent>, client: bool) -> NodeExecutor {
    let targets = TargetDirectory::new();
    targets
        .install(Arc::new(Nodes {
            rows: vec![
                node("tgt_builder", true, true, true),
                node("tgt_web", false, true, true),
                node("tgt_plain", false, false, true),
                node("tgt_away", true, true, false),
            ],
            agent,
        }))
        .unwrap();
    NodeExecutor::new(
        targets,
        Images {
            client: client.then(|| pinned("ghcr.io/ever-co/ever-one-builder", 'c')),
            buildkit: BUILDKIT_IMAGE.into(),
        },
    )
}

fn job() -> BuildJob {
    BuildJob {
        build_id: "bld_1".into(),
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
        limits: Limits::default(),
        trust: Trust::Trusted,
        no_cache: false,
        debug: false,
        registry_cas: std::collections::BTreeMap::new(),
    }
}

#[tokio::test]
async fn linked_nodes_that_build_are_offered_by_their_role() {
    let ex = executor(Agent::new(|_, _| Ok(json!({}))), true);
    let builders = ex.builders(WorkspaceId::new()).await.unwrap();
    let by_id: BTreeMap<&str, &BuilderInfo> = builders.iter().map(|b| (b.id.as_str(), b)).collect();
    // A builder node with its slots; a workload node for its own resources, one slot; a node
    // without the capability or without a link is not offered.
    assert_eq!(by_id.len(), 2, "{builders:?}");
    let b = by_id["tgt_builder"];
    assert_eq!(
        (b.tier, b.slots, b.executor.as_str()),
        (BuilderTier::Node, 3, KIND)
    );
    assert_eq!(b.arch, ["amd64"]);
    let t = by_id["tgt_web"];
    assert_eq!((t.tier, t.slots), (BuilderTier::Target, 1));
    // Without a builder image, nothing is offered and nothing starts.
    let off = executor(Agent::new(|_, _| Ok(json!({}))), false);
    assert_eq!(
        off.builders(WorkspaceId::new()).await.unwrap(),
        Vec::<ever_one_build_api::BuilderInfo>::new()
    );
    let on = Assignment {
        builder: Some("tgt_builder".into()),
        ..Assignment::default()
    };
    assert!(matches!(
        off.start(job(), &on, "k").await,
        Err(ExecutorError::Unsupported(_))
    ));
}

#[tokio::test]
async fn a_build_starts_on_its_node_once_per_key_and_is_read_by_cursor() {
    let agent = Agent::new(|command, payload| match command {
        "build.run" => Ok(json!({ "build_id": payload["build_id"], "replay": false })),
        "build.events" => Ok(serde_json::to_value(EventPage {
            events: vec![Sequenced {
                seq: payload["after"].as_u64().unwrap() + 1,
                event: BuildEvent::Log {
                    stream: LogStream::Stdout,
                    line: "#1 load build definition".into(),
                },
            }],
            next: payload["after"].as_u64().unwrap() + 1,
            finished: Some(Outcome::Canceled),
        })
        .unwrap()),
        "build.cancel" => Ok(json!({})),
        other => panic!("unexpected {other}"),
    });
    let ex = executor(agent.clone(), true);
    let on = Assignment {
        builder: Some("tgt_web".into()),
        slot: 0,
        target_fallback: true,
    };
    let handle = ex.start(job(), &on, "run:bld_1:build").await.unwrap();
    assert_eq!(
        handle,
        BuildHandle {
            executor: KIND.into(),
            id: "bld_1".into(),
            builder: Some("tgt_web".into()),
        }
    );
    ex.start(job(), &on, "run:bld_1:build").await.unwrap();
    let page = ex.events(&handle, 4).await.unwrap();
    assert_eq!((page.next, page.finished), (5, Some(Outcome::Canceled)));
    ex.events(&handle, 4).await.unwrap();
    ex.cancel(&handle).await.unwrap();
    let sent = agent.sent();
    // The run: the client and buildkit images, capped on a workload node; the same key twice.
    let (name, payload, key) = &sent[0];
    assert_eq!(name, "build.run");
    // No job, no secret: a lease the node asks for the job with.
    assert!(payload.get("job").is_none());
    let text = payload.to_string();
    assert!(!text.contains("push-secret") && !text.contains("clone-secret"));
    assert_eq!(payload["build_id"], "bld_1");
    assert!(payload["lease"].as_str().unwrap().len() >= 52);
    assert_eq!(payload["capped"], true);
    assert_eq!(payload["buildkit"]["image"], BUILDKIT_IMAGE);
    assert!(
        payload["client_image"]
            .as_str()
            .unwrap()
            .contains("@sha256:")
    );
    assert_eq!(key, "run:bld_1:build");
    assert_eq!(sent[1].2, "run:bld_1:build");
    // Reads: the cursor, and a fresh key each time (an agent answers a key it saw with its
    // first answer).
    assert_eq!(sent[2].1, json!({ "build_id": "bld_1", "after": 4 }));
    assert_ne!(sent[2].2, sent[3].2);
    assert_eq!(sent[4].0, "build.cancel");
}

#[tokio::test]
async fn the_agents_refusals_keep_their_meaning() {
    for (code, want) in [
        ("busy", "the builder is busy"),
        ("not_found", "not found"),
        ("invalid", "invalid"),
        ("unsupported", "not supported"),
        ("failed", "the builder failed"),
    ] {
        let ex = executor(
            Agent::new(move |_, _| {
                Err(AgentCallError::Refused {
                    code: code.into(),
                    message: "no".into(),
                })
            }),
            true,
        );
        let handle = BuildHandle {
            executor: KIND.into(),
            id: "bld_1".into(),
            builder: Some("tgt_builder".into()),
        };
        let e = ex.events(&handle, 0).await.unwrap_err();
        assert!(e.to_string().starts_with(want), "{code}: {e}");
    }
    assert!(matches!(
        agent_error(AgentCallError::Target(TargetError::Unsupported("x".into()))),
        ExecutorError::Unsupported(m) if m.contains("does not build")
    ));
    assert!(matches!(
        agent_error(AgentCallError::Target(TargetError::Unreachable("x".into()))),
        ExecutorError::Unavailable(_)
    ));
    assert!(matches!(
        agent_error(AgentCallError::Unconfirmed("x".into())),
        ExecutorError::Unavailable(_)
    ));
    // A node whose agent is not linked, or no node at all.
    let ex = executor(Agent::new(|_, _| Ok(json!({}))), true);
    for builder in [Some("tgt_away"), None] {
        let handle = BuildHandle {
            executor: KIND.into(),
            id: "bld_1".into(),
            builder: builder.map(str::to_owned),
        };
        assert!(ex.cancel(&handle).await.is_err());
    }
}

#[test]
fn images_come_pinned_from_the_environment_or_the_settings() {
    let defaults = Images::of(&Settings::default(), None, None).unwrap();
    assert_eq!(defaults.client, None);
    assert_eq!(defaults.buildkit, BUILDKIT_IMAGE);
    assert!(node::pinned(BUILDKIT_IMAGE));
    let settings = Settings {
        client_image: Some(pinned("ghcr.io/ever-co/ever-one-builder", 'a')),
        buildkit_image: None,
    };
    let env_client = pinned("registry.example.com/builder", 'e');
    let from_env = Images::of(&settings, Some(env_client.clone()), None).unwrap();
    assert_eq!(from_env.client.as_deref(), Some(env_client.as_str()));
    let floating = Settings {
        client_image: Some("ghcr.io/ever-co/ever-one-builder:latest".into()),
        buildkit_image: None,
    };
    assert!(Images::of(&floating, None, None).is_err());
    let floating_kit = Some("moby/buildkit:latest".to_owned());
    assert!(Images::of(&Settings::default(), None, floating_kit).is_err());
    assert!(crate::settings(&json!({ "client_image": "x", "extra": 1 })).is_err());
}

#[tokio::test]
async fn the_job_goes_to_the_builds_server_only_until_it_starts() {
    use ever_one_node_proto::AskHandler as _;
    let agent = Agent::new(|command, payload| match command {
        "build.run" => Ok(json!({ "build_id": payload["build_id"] })),
        "build.events" => Ok(serde_json::to_value(EventPage {
            events: vec![Sequenced {
                seq: 1,
                event: BuildEvent::Log {
                    stream: LogStream::Stdout,
                    line: "started".into(),
                },
            }],
            next: 1,
            finished: None,
        })
        .unwrap()),
        other => panic!("unexpected {other}"),
    });
    let ex = executor(agent.clone(), true);
    let on = Assignment {
        builder: Some("tgt_builder".into()),
        ..Assignment::default()
    };
    let handle = ex.start(job(), &on, "run:bld_1:build").await.unwrap();
    let lease = agent.sent()[0].1["lease"].as_str().unwrap().to_owned();
    let asks = ex.job_asks();
    let ask = |lease: &str| json!({ "build_id": "bld_1", "lease": lease });
    let code = |o: ever_one_node_proto::Outcome| match o {
        ever_one_node_proto::Outcome::Error { code, .. } => code.as_str().to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    };
    // Another server, or a wrong lease: no job.
    assert_eq!(
        code(asks.answer("srv_tgt_web", &ask(&lease)).await),
        "forbidden"
    );
    assert_eq!(
        code(asks.answer("srv_tgt_builder", &ask("nope")).await),
        "not_found"
    );
    // The build's server, with its lease: the job, secrets included.
    match asks.answer("srv_tgt_builder", &ask(&lease)).await {
        ever_one_node_proto::Outcome::Ok { value } => {
            let answer: JobAnswer = serde_json::from_value(value).unwrap();
            assert_eq!(answer.job.build_id, "bld_1");
            assert!(
                serde_json::to_string(&answer.job)
                    .unwrap()
                    .contains("push-secret")
            );
        }
        other => panic!("expected the job, got {other:?}"),
    }
    // Once the build has events, the job is gone.
    ex.events(&handle, 0).await.unwrap();
    assert_eq!(
        code(asks.answer("srv_tgt_builder", &ask(&lease)).await),
        "not_found"
    );
}
