//! Run the real node reconciler, task journal and edge on the in-process engine.
//! Only the gateway container, domain authority and policy providers are stand-ins.

use async_trait::async_trait;
use ever_one_app_gateway_api::{
    Access, AppProbe, AppSignIn, Form, GatewayMode, Place, ProbeResult, fake::FakeGateway,
};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload_target::{
    AgentChannel, AgentRole, Plan, SingleUseToken, TargetCx, TargetDirectory, TargetDraft,
    TargetRegistrar,
};
use ever_one_edge_api::{Auth, EdgeSettings, RouteHosts, RouteNames, RouteOwner, Tls};
use ever_one_node_proto::gateway::{GatewayLooked, GatewayServing};
use serde_json::Value;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use super::*;
use crate::testing::InProcessNode;

struct Linked {
    node: Arc<InProcessNode>,
    installed: Mutex<Option<GatewayApply>>,
    network: String,
    bypass: AtomicBool,
    legacy: AtomicBool,
    lost_ack: AtomicBool,
}

#[async_trait]
impl AgentChannel for Linked {
    fn connected(&self) -> bool {
        self.node.connected()
    }
    async fn call(
        &self,
        name: &str,
        payload: Value,
        key: IdempotencyKey,
    ) -> Result<Value, TargetError> {
        match name {
            APP_GATEWAY_LOOK => {
                let check: GatewayCheck = serde_json::from_value(payload["check"].clone()).unwrap();
                let (routes, ready) = self.node.edge().gateway_scopes(&check.routes).await;
                let installed = self.installed.lock().unwrap();
                let status = GatewayLooked {
                    serving: installed.as_ref().map(|g| GatewayServing {
                        generation: 1,
                        digest: g.digest.clone(),
                    }),
                    private_network: !self.bypass.load(Ordering::SeqCst),
                    networks: if ready {
                        vec![self.network.clone()]
                    } else {
                        vec![]
                    },
                };
                if self.legacy.load(Ordering::SeqCst) {
                    return Ok(json!(status));
                }
                let gateway = match installed.as_ref() {
                    None => GatewayPlacement::Vacant,
                    Some(g) if g == &check.gateway => GatewayPlacement::Bound,
                    _ => GatewayPlacement::Conflict,
                };
                Ok(json!(GatewayInspection {
                    status,
                    gateway,
                    routes,
                    ready
                }))
            }
            APP_GATEWAY_APPLY => {
                let front = self
                    .node
                    .edge_state()
                    .expect("the edge starts before the gateway");
                assert!(
                    matches!(front.http_routes.as_slice(),[r] if r.auth.is_app() && r.upstreams.is_empty())
                );
                let wanted: GatewayApply = serde_json::from_value(payload).unwrap();
                let mut installed = self.installed.lock().unwrap();
                assert!(
                    installed.replace(wanted.clone()).is_none(),
                    "no unexpected gateway upgrade"
                );
                Ok(json!(GatewayApplied {
                    generation: 1,
                    serving: wanted.digest,
                    private_network: true,
                    networks: vec![],
                    warning: None
                }))
            }
            EDGE_APPLY => {
                if self.installed.lock().unwrap().is_none() {
                    let state: EdgeState =
                        serde_json::from_value(payload["state"].clone()).unwrap();
                    assert!(
                        matches!(state.http_routes.as_slice(),[r] if r.auth.is_app() && r.upstreams.is_empty())
                    );
                }
                let answer = self.node.call(name, payload, key).await?;
                if self.lost_ack.swap(false, Ordering::SeqCst) {
                    return Ok(json!({}));
                }
                Ok(answer)
            }
            "apply" => {
                let before = self.node.edge_state().unwrap();
                assert_eq!(before.http_routes.len(), 2, "routes before app");
                assert!(before.http_routes.iter().all(|r| r.auth.is_app()));
                self.node.call(name, payload, key).await
            }
            _ => self.node.call(name, payload, key).await,
        }
    }
}

struct Directory(Arc<Linked>);
#[async_trait]
impl TargetRegistrar for Directory {
    async fn create(&self, _: TargetDraft) -> Result<String, OneError> {
        unreachable!()
    }
    async fn remove(&self, _: &str) -> Result<(), OneError> {
        unreachable!()
    }
    async fn issue_agent_enrollment(
        &self,
        _: &str,
        _: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        unreachable!()
    }
    async fn link(&self, target: &str) -> Result<Option<AgentLink>, OneError> {
        assert_eq!(target, "tgt_1");
        Ok(Some(self.0.clone()))
    }
}

#[derive(Default)]
struct Domains(AtomicBool);
#[async_trait]
impl RouteNames for Domains {
    async fn hosts(&self, owner: &RouteOwner, _: &[String]) -> Result<RouteHosts, OneError> {
        let host = if owner.resource == "res_home" {
            "apps.example.com"
        } else {
            "notes.example.com"
        };
        Ok(RouteHosts {
            generated: "alias.example.com".into(),
            bound: if self.0.load(Ordering::SeqCst) {
                vec![]
            } else {
                vec![host.into(), "other.example.com".into()]
            },
            refused: Vec::new(),
        })
    }

    fn settings(&self) -> EdgeSettings {
        EdgeSettings::default()
    }
}

#[tokio::test]
async fn signed_container_recovers_the_same_private_release_without_republishing() {
    use ever_one_app_release::{
        private::{
            Destination,
            testing::{Journal, Permit, container, document},
        },
        stages::{Advance, Continue, Stage, StageError},
    };
    use ever_one_app_target_api::{Installation, PrivateAppHosts, Settings};
    use ever_one_deploy_api::workload_target::TargetHealth;
    let mut t = Fixture::new();
    t.target.health = TargetHealth::Healthy;
    let app = &t.route.app;
    let release = container(&document(8080, "/ready")).unwrap();
    let make = || {
        release
            .private_container(Destination {
                wish: &t.wish,
                target: &t.target,
                subject: &t.subject,
                app,
                name: "notes",
                host: "notes.example.com",
                program: "prg_install",
            })
            .unwrap()
    };
    let plan = t
        .adapter
        .signed_app(make(), &t.gateway, &t.home)
        .await
        .unwrap();
    let permit = Permit::new(plan.proposal(), true);
    let gateways = permit.publishers().unwrap();
    let journal = Journal::default();
    let pending = plan
        .review(Arc::new(permit.clone()), &gateways)
        .await
        .unwrap();
    let next = || pending.advance(&release, "rel_first", "dpl_test", &journal);
    assert!(matches!(
        next().await,
        Advance::Stopped(
            Stage::Approved,
            StageError {
                go_on: Continue::Person,
                ..
            }
        )
    ));
    assert!(permit.gateway().app(app).is_none());
    permit.grant();
    let upload = next().await;
    assert!(
        matches!(
            upload,
            Advance::Applied(Stage::Uploaded, _)
                | Advance::Stopped(
                    Stage::Uploaded,
                    StageError {
                        go_on: Continue::Retry,
                        ..
                    }
                )
        ),
        "{upload:?}"
    );
    assert!(permit.gateway().app(app).is_none());
    t.link.node.refresh_edge().await;
    let applied = t.link.node.applies();
    // Reconstruct via the deployment controller's slot after an interruption.
    let root = PrivateAppHosts::default();
    let plugin = root.bound_as_provider("target-node", &["node"]).unwrap();
    plugin.register(Arc::new(t.adapter)).unwrap();
    let hosts = root.bound_to("deployments").unwrap();
    let installation = Installation {
        wish: t.wish.clone(),
        owner: t.gateway.config.pin.owner.clone(),
        image: ever_one_deploy_api::workload::ImageRef {
            registry: "registry.example.com".into(),
            repository: "gateway".into(),
            digest: t.wish.digest.clone(),
        },
        settings: Settings::Node {
            home: t.home.clone(),
        },
    };
    assert!(make().plan(&plugin, &installation).await.is_err());
    let mut changed = installation.clone();
    changed.wish.home_host = "changed.example.com".into();
    assert!(make().plan(&hosts, &changed).await.is_err());
    let mut wrong_image = installation.clone();
    wrong_image.image.digest = sha256("another gateway");
    assert!(make().plan(&hosts, &wrong_image).await.is_err());
    let retry = make()
        .plan(&hosts, &installation)
        .await
        .unwrap()
        .review(Arc::new(permit.clone()), &gateways)
        .await
        .unwrap();
    let again = || retry.advance(&release, "rel_first", "dpl_test", &journal);
    let live = again().await;
    assert!(matches!(live, Advance::Live(_)), "{live:?}");
    assert_eq!(permit.gateway().probes().len(), 4);
    assert_eq!(retry.confirmed().await.unwrap(), Some(1));
    assert_eq!(again().await, live);
    assert_eq!(retry.confirmed().await.unwrap(), Some(1));
    assert_eq!(permit.gateway().probes().len(), 6);
    assert_eq!(t.link.node.applies(), applied);
    permit.expire();
    assert!(matches!(again().await, Advance::Stopped(Stage::Built, _)));
    assert_eq!(permit.gateway().probes().len(), 6);
}

#[tokio::test]
async fn signed_container_uses_its_reviewed_private_route_only() {
    use ever_one_app_release::private::{
        Destination,
        testing::{Permit, container, document},
    };
    use ever_one_deploy_api::workload_target::TargetHealth;
    let mut t = Fixture::new();
    t.target.health = TargetHealth::Healthy;
    let app = &t.route.app;
    let release = container(&document(8080, "/ready")).unwrap();
    let make = || {
        release
            .private_container(Destination {
                wish: &t.wish,
                target: &t.target,
                subject: &t.subject,
                app,
                name: "notes",
                host: "notes.example.com",
                program: "prg_install",
            })
            .unwrap()
    };
    let plan = t
        .adapter
        .signed_app(make(), &t.gateway, &t.home)
        .await
        .unwrap();
    let expected = plan.proposal().route.clone();
    assert_eq!(expected.access.roles, ["editor"]);
    assert_eq!(plan.proposal().envelope, release.envelope_digest());
    let permit = Permit::new(plan.proposal(), true);
    let repeat = t
        .adapter
        .signed_app(make(), &t.gateway, &t.home)
        .await
        .unwrap();
    assert_eq!(plan.proposal().hash(), repeat.proposal().hash());
    let pending = plan
        .review(Arc::new(permit.clone()), &permit.publishers().unwrap())
        .await
        .unwrap();
    assert_eq!(pending.question(), Some("ask_test"));
    assert!(pending.stage().await.is_err());
    assert_eq!(t.link.node.applies(), 0);
    permit.grant();
    let staged = pending.stage().await.unwrap();
    assert!(permit.gateway().app(app).is_none());
    t.link.node.refresh_edge().await;
    assert!(matches!(
        staged.promote().await.unwrap(),
        Published::Accepted { .. }
    ));
    assert_eq!(permit.gateway().app(app), Some(expected));
    let calls = permit.gateway().probes();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|p| p.version == release.envelope_digest()));
    assert!(calls[0].signed_in && !calls[1].signed_in);
    permit.expire();
    assert!(staged.promote().await.is_err());
    assert_eq!(permit.gateway().probes().len(), 2);
}

struct Fixture {
    link: Arc<Linked>,
    domains: Arc<Domains>,
    adapter: NodeTarget,
    target: TargetRow,
    wish: GatewayWish,
    gateway: GatewayApply,
    home: Subject,
    subject: Subject,
    workload: Workload,
    version: String,
    route: AppRoute,
    policy: Arc<FakeGateway>,
    probes: AppProbes,
    publishers: GatewayApps,
}

impl Fixture {
    fn new() -> Self {
        let workspace = WorkspaceId::new();
        let home = Subject::new(
            workspace,
            "01J08888QTDR7GNXC9N4JHFBRZ",
            "env_home",
            "res_home",
        );
        let subject = Subject::new(
            workspace,
            "01J08888QTDR7GNXC9N4JHFBRZ",
            "env_prod",
            "res_app",
        );
        let mut target = TargetRow::new("tgt_1", TargetKind::Node, "fixture");
        target.workspace = Some(workspace);
        let link = Arc::new(Linked {
            node: InProcessNode::new(),
            installed: Mutex::new(None),
            network: compile::network(&subject).name,
            bypass: AtomicBool::new(false),
            legacy: AtomicBool::new(false),
            lost_ack: AtomicBool::new(false),
        });
        let directory = TargetDirectory::new();
        directory
            .install(Arc::new(Directory(link.clone())))
            .unwrap();
        let domains = Arc::new(Domains::default());
        let names = EdgeNames::new();
        names.install(domains.clone()).unwrap();
        let adapter = NodeTarget::new(directory)
            .with_names(names)
            .with_wait(Duration::from_secs(2), Duration::from_millis(5));
        let wish = GatewayWish {
            workspace,
            gateway: "gtw_1".into(),
            target: target.id.clone(),
            home_host: "apps.example.com".into(),
            form: Form::Server,
            place: Place::Yours,
            mode: GatewayMode::On,
            digest: sha256("gateway"),
            policy_key: json!({"kty":"EC","crv":"P-256","x":"A".repeat(43),"y":"A".repeat(43)}),
        };
        let gateway=serde_json::from_value(json!({
            "digest":format!("registry.example.com/gateway@{}",wish.digest),
            "config":{"gateway":wish.gateway,"workspace":format!("wks_{workspace}"),"home":wish.home_host,
            "pin":{"owner":"cp_1","key":wish.policy_key}}
        })).unwrap();
        let workload=serde_json::from_value(json!({
            "processes":[{"name":"web","image":{"registry":"registry.example.com","repository":"notes","digest":sha256("notes")},
                "ports":[{"name":"http","port":8080}],"probes":{"readiness":{"kind":"http","port":"http","path":"/ready"}},
                "replicas":2}],
            "routes":[{"name":"web","hosts":["notes.example.com"],"process":"web","port":"http","auth":"app"}]
        })).unwrap();
        let route = AppRoute {
            app: AppRef {
                workspace,
                app: "app_notes".into(),
                environment: "production".into(),
            },
            target: target.id.clone(),
            resource: Some(subject.resource.clone()),
            host: "notes.example.com".into(),
            upstream: AppUpstream::Port(8080),
            access: Access::default(),
            rights: vec![],
            sign_in: AppSignIn::default(),
            closed_paths: vec![],
            check_paths: vec!["/ready".into()],
        };
        let policy = Arc::new(FakeGateway::new());
        policy.allow_probes(&["/ready"]);
        let probes = AppProbes::new();
        probes.install(policy.clone()).unwrap();
        let publishers = GatewayApps::new();
        publishers.install(policy.clone()).unwrap();
        Self {
            link,
            domains,
            adapter,
            target,
            wish,
            gateway,
            home,
            subject,
            workload,
            version: sha256("release"),
            route,
            policy,
            probes,
            publishers,
        }
    }

    async fn plan(&self) -> Result<PrivatePlan, TargetError> {
        self.adapter
            .private_app(
                &self.target,
                PrivateRelease {
                    wish: &self.wish,
                    gateway: &self.gateway,
                    home: &self.home,
                    subject: &self.subject,
                    app: &self.route.app,
                    workload: &self.workload,
                    version: &self.version,
                },
            )
            .await
    }

    async fn publish(&self, plan: &PrivatePlan) -> Result<Published, TargetError> {
        plan.promote(&self.route, "approved", &self.probes, &self.publishers)
            .await
    }
}

#[tokio::test]
async fn gateway_only_from_first_request_and_replay_after_lost_edge_receipt() {
    let mut f = Fixture::new();
    let plan = f.plan().await.unwrap();
    assert!(f.link.node.edge_state().is_none());
    assert!(!plan.check_host().await.healthy);
    f.link.lost_ack.store(true, Ordering::SeqCst);
    assert!(plan.stage().await.is_err());
    assert_eq!(f.link.node.applies(), 0);
    assert!(f.link.installed.lock().unwrap().is_none());
    plan.stage().await.unwrap();
    assert!(
        f.publish(&plan).await.is_err(),
        "edge has no ready upstream yet"
    );
    assert!(f.policy.probes().is_empty());
    f.link.node.refresh_edge().await;
    let host = plan.check_host().await;
    assert!(host.healthy && host.private_network, "{host:?}");
    let served = f.link.node.edge_state().unwrap();
    let home = served
        .http_routes
        .iter()
        .find(|r| r.hosts == [f.wish.home_host.clone()])
        .unwrap();
    assert!(home.upstreams.is_empty() && home.auth.is_app());
    let app = served
        .http_routes
        .iter()
        .find(|r| r.hosts == [f.route.host.clone()])
        .unwrap();
    assert_eq!(
        app.auth,
        Auth::App {
            app: "app_notes".into()
        }
    );
    assert_eq!(app.tls, Tls::Acme);
    assert_eq!(app.upstreams.len(), 2);
    assert!(
        app.upstreams
            .iter()
            .all(|u| u.process == "env_prod/res_app/web" && u.port == 8080 && u.address.is_some())
    );
    assert_eq!(
        f.publish(&plan).await.unwrap(),
        Published::Accepted { version: 1 }
    );
    let probes = f.policy.probes();
    assert_eq!(probes.len(), 2);
    assert!(probes[0].signed_in && !probes[1].signed_in);
    assert!(
        probes
            .iter()
            .all(|p| p.version == f.version && p.path == "/ready" && p.app == f.route.app)
    );
    assert_eq!(f.policy.app(&f.route.app).as_ref(), Some(&f.route));
    f.plan().await.unwrap().stage().await.unwrap();
    assert_eq!(f.link.node.applies(), 1);
    f.version = sha256("another release");
    assert!(f.plan().await.is_err());
    assert_eq!(f.link.node.edge_state().unwrap(), served);
}

#[tokio::test]
async fn ordinary_workload_and_unsupported_placements_do_not_start_the_app() {
    let mut f = Fixture::new();
    let cx = TargetCx::new();
    let now = f.adapter.observe(&cx, &f.target, &f.subject).await.unwrap();
    assert!(
        f.adapter
            .plan(&cx, &f.target, &f.workload, &now)
            .await
            .is_err()
    );
    let forged = Plan::diff(&f.workload, &now);
    assert!(
        f.adapter
            .apply(&cx, &f.target, &forged, IdempotencyKey::derived("forged"))
            .await
            .is_err()
    );
    f.link.legacy.store(true, Ordering::SeqCst);
    assert!(f.plan().await.is_err());
    f.link.legacy.store(false, Ordering::SeqCst);
    f.target.workspace = None;
    assert!(f.plan().await.is_err());
    f.target.workspace = Some(f.wish.workspace);
    f.target.kind = TargetKind::NodePool;
    assert!(f.plan().await.is_err());
    f.target.kind = TargetKind::Node;
    f.wish.mode = GatewayMode::Shadow;
    assert!(f.plan().await.is_err());
    f.wish.mode = GatewayMode::On;
    f.workload.routes[0].public_paths.push("/ready".into());
    assert!(f.plan().await.is_err());
    f.workload.routes[0].public_paths.clear();
    f.domains.0.store(true, Ordering::SeqCst);
    assert!(f.plan().await.is_err());
    assert!(f.link.node.edge_state().is_none());
    assert!(f.link.installed.lock().unwrap().is_none());
    assert_eq!(f.link.node.applies(), 0);
}

#[tokio::test]
async fn no_private_promotion_on_domain_drift_wrong_port_or_direct_reach() {
    let mut f = Fixture::new();
    let plan = f.plan().await.unwrap();
    plan.stage().await.unwrap();
    f.link.node.refresh_edge().await;
    assert!(plan.check_host().await.healthy);
    f.domains.0.store(true, Ordering::SeqCst);
    assert!(f.publish(&plan).await.is_err());
    f.domains.0.store(false, Ordering::SeqCst);
    f.link.bypass.store(true, Ordering::SeqCst);
    assert!(!plan.check_host().await.private_network);
    assert!(f.publish(&plan).await.is_err());
    f.link.bypass.store(false, Ordering::SeqCst);
    f.route.upstream = AppUpstream::Port(1234);
    assert!(f.publish(&plan).await.is_err());
    f.route.upstream = AppUpstream::Port(8080);
    assert!(
        plan.promote(&f.route, "approved", &AppProbes::new(), &f.publishers)
            .await
            .is_err()
    );
    assert!(f.policy.probes().is_empty());
    assert!(f.policy.app(&f.route.app).is_none());
}

#[tokio::test]
async fn no_shadow_host_alias_or_downgrade_and_refresh_keeps_the_exact_host() {
    let f = Fixture::new();
    let plan = f.plan().await.unwrap();
    plan.stage().await.unwrap();
    f.link.node.refresh_edge().await;
    let [_, private] = plan.routes().await.unwrap();
    let app = &plan.scopes[1];
    let spec = &app.workload.routes[0];
    let sent = crate::scopes::Sent {
        subject: app.subject.clone(),
        declared: [(spec.name.clone(), spec.hosts.clone())]
            .into_iter()
            .collect(),
        state: private.clone(),
    };
    let refreshed = edge::refreshed(&plan.names, &sent, false).await.unwrap();
    assert_eq!(refreshed.routes[0].1, spec.hosts);
    let edge = f.link.node.edge();
    for (scope, host, process) in [
        (
            "env_prod/res_other",
            "notes.example.com",
            "env_prod/res_other/web",
        ),
        (
            "env_prod/res_other",
            "*.example.com",
            "env_prod/res_other/web",
        ),
        ("env_prod/res_other", "other.example.com", "res_app/web"),
        (
            "env_prod/res_app",
            "notes.example.com",
            "env_prod/res_app/web",
        ),
    ] {
        let mut direct = private.clone();
        let r = &mut direct.http_routes[0];
        r.auth = Auth::None;
        r.id = format!("{scope}/direct");
        r.path = "/admin".into();
        r.hosts = vec![host.into()];
        r.upstreams[0].process = process.into();
        assert!(edge.apply_scoped(Some(scope), &direct).await.is_err());
    }
    assert!(plan.check_host().await.healthy);
}

struct BadProbe(Option<Arc<Linked>>);

/// Run against an empty, disposable database. Refuse an existing schema and
/// never replace tables, credentials or bindings in a configured install.
#[tokio::test]
#[ignore = "requires an empty loopback PostgreSQL database on ONE_GATEWAY_TEST_PORT"]
async fn scoped_replay_and_ordinary_apply_guard_survive_controller_restart() {
    let port = std::env::var("ONE_GATEWAY_TEST_PORT")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let db = sqlx::postgres::PgConnectOptions::new()
        .host("127.0.0.1")
        .port(port)
        .database("one_gateway_test")
        .username("postgres")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(db)
        .await
        .unwrap();
    sqlx::query("CREATE SCHEMA p_target_node")
        .execute(&pool)
        .await
        .unwrap();
    // Use the plugin's actual schema, including the versioned route receipts.
    for migration in crate::MIGRATIONS {
        sqlx::raw_sql(migration.sql).execute(&pool).await.unwrap();
    }
    let scopes = crate::scopes::Scopes::new(pool.clone());
    let mut f = Fixture::new();
    f.adapter = f.adapter.with_scopes(scopes.clone());
    f.link.lost_ack.store(true, Ordering::SeqCst);
    assert!(f.plan().await.unwrap().stage().await.is_err());
    f.plan().await.unwrap().stage().await.unwrap();
    f.link.node.refresh_edge().await;
    let scope = compile::scope(&f.subject);
    let before = scopes.sent(&f.target.id, &scope).await.unwrap().unwrap();
    assert!(before.state.certificates.is_empty());
    assert_eq!(before.declared["web"], [f.route.host.clone()]);
    let current = f.plan().await.unwrap();
    current.stage().await.unwrap();
    let after = scopes.sent(&f.target.id, &scope).await.unwrap().unwrap();
    assert_eq!(after.state, before.state);
    // Forging an ordinary plan cannot mutate the serving process before edge checks.
    let cx = TargetCx::new();
    let now = f.adapter.observe(&cx, &f.target, &f.subject).await.unwrap();
    f.workload.routes.clear();
    f.workload.processes[0].image.digest = sha256("ordinary");
    let forged = Plan::diff(&f.workload, &now);
    assert!(
        f.adapter
            .apply(&cx, &f.target, &forged, IdempotencyKey::derived("ordinary"))
            .await
            .is_err()
    );
    assert_eq!(f.link.node.applies(), 1);
    assert!(current.check_host().await.healthy);
    pool.close().await;
}
#[async_trait]
impl AppProbe for BadProbe {
    async fn call(&self, call: &ProbeCall) -> Result<ProbeResult, OneError> {
        let mut status = 200;
        if !call.signed_in
            && let Some(link) = &self.0
        {
            link.bypass.store(true, Ordering::SeqCst);
            status = 403;
        }
        Ok(ProbeResult {
            status,
            milliseconds: 1,
            body_sha256: "0".repeat(64),
        })
    }
}

#[tokio::test]
async fn anonymous_acceptance_or_drift_during_a_test_order_stops_the_switch() {
    let f = Fixture::new();
    let plan = f.plan().await.unwrap();
    plan.stage().await.unwrap();
    f.link.node.refresh_edge().await;
    for link in [None, Some(f.link.clone())] {
        let probe = AppProbes::new();
        probe.install(Arc::new(BadProbe(link))).unwrap();
        assert!(
            plan.promote(&f.route, "approved", &probe, &f.publishers)
                .await
                .is_err()
        );
    }
    assert!(f.link.bypass.load(Ordering::SeqCst));
    assert!(f.policy.app(&f.route.app).is_none());
}
