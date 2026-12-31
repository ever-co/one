//! An isolated API server with admission, status, controller and denial fixtures.
//! The real Kubernetes Client talks HTTP over loopback. No cluster credential is read.

use super::*;
use crate::adapter::{ClusterSettings, Connected, Connector};
use ever_one_app_gateway_api::{Access, AppSignIn, SignInMode, fake::FakeGateway};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::{ImageRef, RouteAuth, sha256};
use ever_one_k8s_apply::testing::{FakeApiServer, Recorded};
use ever_one_k8s_render::{routes::RouteApi, tls::Tls};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

struct Cluster(String, RouteApi);

#[async_trait::async_trait]
impl Connector for Cluster {
    async fn connect(&self, _: &TargetRow) -> Result<Connected, TargetError> {
        Ok(Connected {
            client: Client::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                &self.0,
                "fixture",
            ),
            settings: ClusterSettings {
                route_api: self.1.clone(),
                ingress_namespaces: vec!["edge".into()],
                tls: Tls::ClusterIssuer("trusted".into()),
                ..ClusterSettings::default()
            },
        })
    }
}

fn conditions(kinds: &[&str]) -> Value {
    json!(
        kinds
            .iter()
            .map(|kind| json!({"type":kind,"status":"True","observedGeneration":1}))
            .collect::<Vec<_>>()
    )
}

#[derive(Default)]
struct State {
    held: BTreeMap<String, Value>,
    fault: Fault,
}

#[derive(Default, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    Extra,
    Exposed,
    WrongAccount,
    WrongProbe,
    Open,
    Mutate,
    Collocate,
    Drift,
}

impl State {
    fn insert(&mut self, req: &Recorded) -> (StatusCode, Value) {
        let mut obj = req.json();
        let path = format!("{}/{}", req.path, obj["metadata"]["name"].as_str().unwrap());
        obj["metadata"]["uid"] = json!(path);
        obj["metadata"]["generation"] = json!(1);
        match obj["kind"].as_str().unwrap() {
            "Deployment" => {
                let copies = obj["spec"]["replicas"].clone();
                obj["status"] = json!({"observedGeneration":1,"updatedReplicas":copies,"readyReplicas":copies,
                    "availableReplicas":copies,"replicas":copies});
            }
            "HTTPRoute" => {
                obj["status"] = json!({"parents":[{"parentRef":obj["spec"]["parentRefs"][0],
                    "conditions":conditions(&["Accepted","ResolvedRefs"])}]});
            }
            "Service" if self.fault == Fault::Mutate => obj["spec"]["type"] = json!("NodePort"),
            "Ingress" => {
                obj["status"] =
                    json!({"loadBalancer":{"ingress":[{"hostname":"ingress.example.org"}]}});
            }
            "Job" => {
                obj["status"] = if self.fault == Fault::Open {
                    json!({"failed":1})
                } else {
                    json!({"succeeded":1,"conditions":conditions(&["Complete"])})
                }
            }
            _ => {}
        }
        if req.query.is_none() && self.held.insert(path, obj.clone()).is_some() {
            return (StatusCode::CONFLICT, json!({}));
        }
        (StatusCode::CREATED, obj)
    }

    fn list_pods(&self, req: &Recorded) -> Value {
        let ns = req.path.split('/').nth(4).unwrap();
        if let Some(job) = self.held.values().find(|value| {
            value["kind"] == "Job"
                && req
                    .query
                    .as_ref()
                    .is_some_and(|q| q.contains(value["metadata"]["name"].as_str().unwrap()))
        }) {
            let mut pod = job["spec"]["template"].clone();
            pod["metadata"]["namespace"] = json!(ns);
            pod["metadata"]["ownerReferences"] = json!([{"controller":true,"kind":"Job",
                "uid":job["metadata"]["uid"],"name":job["metadata"]["name"]}]);
            pod["status"] = json!({"phase":"Succeeded","containerStatuses":[{"name":"isolation",
                "state":{"terminated":{"exitCode":0}}}]});
            if self.fault == Fault::WrongProbe {
                pod["spec"]["containers"][0]["args"] = json!(["no-check"]);
            }
            return json!({"items":[pod]});
        }
        let deployment = self
            .held
            .values()
            .find(|v| {
                v["kind"] == "Deployment"
                    && v["metadata"]["namespace"] == ns
                    && req.query.as_ref().is_some_and(|q| {
                        v["spec"]["selector"]["matchLabels"]
                            .as_object()
                            .unwrap()
                            .values()
                            .all(|v| q.contains(v.as_str().unwrap()))
                    })
            })
            .unwrap();
        let template = &deployment["spec"]["template"];
        let items:Vec<_>=(0..deployment["spec"]["replicas"].as_u64().unwrap()).map(|i|{
            let mut pod=template.clone();
            let node=if self.fault==Fault::Collocate{0}else{i};
            pod["metadata"]["uid"]=json!(format!("pod-{ns}-{i}"));
            pod["metadata"]["namespace"]=json!(ns);
            pod["spec"]["nodeName"]=json!(format!("node-{node}"));
            pod["status"]=json!({"phase":"Running","podIP":format!("10.1.2.{}",i+1),"conditions":conditions(&["Ready"])});
            pod
        }).collect();
        json!({"items":items})
    }

    fn answer(&mut self, req: &Recorded) -> (StatusCode, Value) {
        let path = &req.path;
        if path.ends_with("/selfsubjectreviews") {
            let user = if self.fault == Fault::WrongAccount {
                "other"
            } else {
                "system:serviceaccount:ever-one-system:ever-one"
            };
            return (
                StatusCode::CREATED,
                json!({"status":{"userInfo":{"username":user}}}),
            );
        }
        if req.method == Method::PATCH && path.contains("/resourcequotas/") {
            return (StatusCode::OK, req.json());
        }
        if req.method == Method::POST {
            return self.insert(req);
        }
        assert_eq!(req.method, Method::GET);
        let body = if path.ends_with("/services") || path.ends_with("/deployments") {
            let mut items: Vec<_> = self
                .held
                .iter()
                .filter(|(p, _)| p.starts_with(&format!("{path}/")))
                .map(|(_, v)| v.clone())
                .collect();
            if self.fault == Fault::Exposed {
                items.push(json!({"spec":{"type":"LoadBalancer"}}));
            }
            json!({"items":items})
        } else if path.ends_with("/networkpolicies") {
            let mut items: Vec<_> = self
                .held
                .iter()
                .filter(|(p, _)| p.starts_with(&format!("{path}/")))
                .map(|(_, v)| v.clone())
                .collect();
            if self.fault == Fault::Extra {
                items.push(json!({"spec":{"ingress":[{}]}}));
            }
            json!({"items":items})
        } else if path.ends_with("/pods") {
            self.list_pods(req)
        } else if path.contains("/gateways/") {
            json!({"metadata":{"uid":"tls-edge","generation":1},"spec":{"listeners":[
                {"name":"https","protocol":"HTTPS","port":443,"tls":{"certificateRefs":[{"name":"cert"}]}}
            ]},"status":{"listeners":[{"name":"https","conditions":conditions(&["Programmed","ResolvedRefs"])}]}})
        } else if let Some((_, cert)) = path.split_once("/certificates/") {
            let route = self
                .held
                .values()
                .find(|v| v["kind"] == "Ingress" && v["spec"]["tls"][0]["secretName"] == cert)
                .unwrap();
            json!({"metadata":{"uid":path,"generation":1},"spec":{"secretName":cert,"dnsNames":route["spec"]["tls"][0]["hosts"]},
                "status":{"conditions":conditions(&["Ready"])}})
        } else if let Some(existing) = self.held.get(path) {
            let mut obj = existing.clone();
            if self.fault == Fault::Drift && obj["kind"] == "Job" {
                for route in self.held.values_mut().filter(|v| v["kind"] == "HTTPRoute") {
                    route["status"]["parents"][0]["conditions"][0]["observedGeneration"] = json!(0);
                }
                obj["status"]["failed"] = json!(0);
            }
            obj
        } else {
            return (StatusCode::NOT_FOUND, json!({}));
        };
        (StatusCode::OK, body)
    }
}

struct Test {
    api: FakeApiServer,
    state: Arc<Mutex<State>>,
    adapter: KubernetesTarget,
    target: TargetRow,
    wish: GatewayWish,
    gateway: Gateway,
    app: AppRef,
    subject: Subject,
    workload: Workload,
    probes: AppProbes,
    publishers: GatewayApps,
    fake: FakeGateway,
}

fn image(name: &str) -> ImageRef {
    ImageRef {
        registry: "registry.example.org".into(),
        repository: name.into(),
        digest: sha256(name),
    }
}

impl Test {
    async fn new(ingress: bool) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let api = FakeApiServer::new();
        let fixture = state.clone();
        api.answer_with(move |req| Some(fixture.lock().unwrap().answer(req)));
        let route_api = if ingress {
            RouteApi::Ingress {
                class: Some("nginx".into()),
                nginx: true,
            }
        } else {
            RouteApi::Gateway {
                namespace: "edge".into(),
                name: "primary".into(),
            }
        };
        let adapter = KubernetesTarget::new(Arc::new(Cluster(api.serve().await, route_api)));
        let workspace = WorkspaceId::new();
        let mut target = TargetRow::new("tgt_1", TargetKind::Kubernetes, "test");
        target.workspace = Some(workspace);
        let gateway = Gateway {
            id: "gtw_1".into(),
            workspace: format!("wks_{workspace}"),
            target: target.id.clone(),
            home: "apps.example.org".into(),
            owner: "cp_1".into(),
            image: image("gateway"),
            bridge: image("bridge"),
            policy_key: json!({"kty":"EC","crv":"P-256","x":"A".repeat(43),"y":"A".repeat(43)}),
            control_host: "one.example.org".into(),
            secret: "gateway-store".into(),
            controller: "edge".into(),
            controller_labels: BTreeMap::from([("app".into(), "ingress".into())]),
            entry_ranges: vec!["10.1.0.0/16".into()],
            listener: "https".into(),
        };
        let wish = GatewayWish {
            gateway: gateway.id.clone(),
            workspace,
            target: target.id.clone(),
            home_host: gateway.home.clone(),
            form: Form::Server,
            place: Place::Yours,
            mode: GatewayMode::On,
            digest: gateway.image.digest.clone(),
            policy_key: gateway.policy_key.clone(),
        };
        let app = AppRef {
            workspace,
            app: "app_1".into(),
            environment: "production".into(),
        };
        let subject = Subject::new(workspace, "01J08888QTDR7GNXC9N4JHFBRZ", "env_1", "res_1");
        let workload=serde_json::from_value(json!({
            "processes":[{"name":"web","image":image("notes"),"ports":[{"name":"http","port":3000,"expose":"public"}],
                "probes":{"readiness":{"kind":"http","port":"http","path":"/health"}}}],
            "routes":[{"name":"notes","process":"web","port":"http","auth":"app","hosts":["notes.example.org"]}]
        })).unwrap();
        let fake = FakeGateway::new();
        let publishers = GatewayApps::new();
        let probes = AppProbes::new();
        fake.allow_probes(&["/health"]);
        publishers.install(Arc::new(fake.clone())).unwrap();
        probes.install(Arc::new(fake.clone())).unwrap();
        Self {
            api,
            state,
            adapter,
            target,
            wish,
            gateway,
            app,
            subject,
            workload,
            probes,
            publishers,
            fake,
        }
    }

    async fn plan(&self, version: &str) -> Result<PrivatePlan, TargetError> {
        self.adapter
            .private_app(
                &self.target,
                PrivateRelease {
                    wish: &self.wish,
                    gateway: &self.gateway,
                    app: &self.app,
                    subject: &self.subject,
                    workload: &self.workload,
                    version: &sha256(version),
                },
            )
            .await
    }

    fn route(&self, plan: &PrivatePlan) -> AppRoute {
        AppRoute {
            app: self.app.clone(),
            target: self.target.id.clone(),
            resource: Some(self.subject.resource.clone()),
            host: "notes.example.org".into(),
            upstream: AppUpstream::Service(plan.candidate().upstream.clone()),
            access: Access::default(),
            rights: vec![],
            sign_in: AppSignIn {
                mode: SignInMode::Headers,
                ..Default::default()
            },
            closed_paths: vec![],
            check_paths: vec!["/health".into()],
        }
    }

    async fn switch(&self, plan: &PrivatePlan) -> Result<Published, TargetError> {
        plan.promote(
            &self.route(plan),
            "approval",
            &self.probes,
            &self.publishers,
        )
        .await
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
    let mut t = Test::new(false).await;
    t.target.health = TargetHealth::Healthy;
    let app = &t.app;
    let release = container(&document(3000, "/health")).unwrap();
    let make = || {
        release
            .private_container(Destination {
                wish: &t.wish,
                target: &t.target,
                subject: &t.subject,
                app,
                name: "notes",
                host: "notes.example.org",
                program: "prg_install",
            })
            .unwrap()
    };
    let plan = t.adapter.signed_app(make(), &t.gateway).await.unwrap();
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
        matches!(upload, Advance::Applied(Stage::Uploaded, _)),
        "{upload:?}"
    );
    assert!(permit.gateway().app(app).is_none());

    // Reconstruct via the deployment controller's slot after an interruption.
    let root = PrivateAppHosts::default();
    let plugin = root
        .bound_as_provider("kubernetes", &["kubernetes"])
        .unwrap();
    plugin.register(Arc::new(t.adapter)).unwrap();
    let hosts = root.bound_to("deployments").unwrap();
    let installation = Installation {
        wish: t.wish.clone(),
        owner: t.gateway.owner.clone(),
        image: t.gateway.image.clone(),
        settings: Settings::Kubernetes {
            bridge: t.gateway.bridge.clone(),
            control_host: t.gateway.control_host.clone(),
            secret: t.gateway.secret.clone(),
            controller: t.gateway.controller.clone(),
            controller_labels: t.gateway.controller_labels.clone(),
            entry_ranges: t.gateway.entry_ranges.clone(),
            listener: t.gateway.listener.clone(),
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
    let mut t = Test::new(false).await;
    t.target.health = TargetHealth::Healthy;
    let app = &t.app;
    let release = container(&document(3000, "/health")).unwrap();
    let make = || {
        release
            .private_container(Destination {
                wish: &t.wish,
                target: &t.target,
                subject: &t.subject,
                app,
                name: "notes",
                host: "notes.example.org",
                program: "prg_install",
            })
            .unwrap()
    };
    let plan = t.adapter.signed_app(make(), &t.gateway).await.unwrap();
    let expected = plan.proposal().route.clone();
    assert_eq!(expected.access.roles, ["editor"]);
    assert_eq!(plan.proposal().envelope, release.envelope_digest());
    let permit = Permit::new(plan.proposal(), false);
    let repeat = t.adapter.signed_app(make(), &t.gateway).await.unwrap();
    assert_eq!(plan.proposal().hash(), repeat.proposal().hash());
    let pending = plan
        .review(Arc::new(permit.clone()), &permit.publishers().unwrap())
        .await
        .unwrap();
    assert!(pending.question().is_none());
    assert!(t.api.take().is_empty());
    let staged = pending.stage().await.unwrap();
    assert!(permit.gateway().app(app).is_none());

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

#[tokio::test]
async fn each_tls_api_only_routes_to_gateway_and_requires_private_checks() {
    for ingress in [false, true] {
        let t = Test::new(ingress).await;
        let plan = t.plan("first").await.unwrap();
        assert!(t.api.take().is_empty());
        for manifest in [&plan.candidate().route, &plan.candidate().home_route] {
            let spec = &manifest.body["spec"];
            if ingress {
                assert!(plan.candidate().grant.is_none());
                assert_eq!(
                    manifest.namespace.as_deref(),
                    Some(plan.installation().namespace.name.as_str())
                );
                assert_eq!(
                    spec["rules"][0]["http"]["paths"][0]["backend"]["service"]["name"],
                    "ever-app-gateway"
                );
                assert!(spec["tls"][0]["secretName"].is_string());
            } else {
                let backend = &spec["rules"][0]["backendRefs"][0];
                assert_eq!(backend["namespace"], plan.installation().namespace.name);
                assert_eq!(backend["name"], "ever-app-gateway");
                assert_eq!(backend["port"], 8080);
                assert_eq!(spec["parentRefs"][0]["sectionName"], "https");
                let grant = &plan.candidate().grant.as_ref().unwrap().body["spec"];
                assert_eq!(grant["to"][0]["name"], "ever-app-gateway");
                assert_eq!(
                    grant["from"][0]["namespace"],
                    plan.candidate().namespace.name
                );
            }
        }
        plan.stage().await.unwrap();
        let calls = t.api.take();
        assert!(!calls.iter().any(|r| r.path.contains("/secrets")));
        assert!(
            calls
                .iter()
                .filter(|r| r.method == Method::POST
                    && r.query.is_none()
                    && !r.path.ends_with("/selfsubjectreviews"))
                .all(|r| calls
                    .iter()
                    .any(|earlier| earlier.query.as_deref() == Some("dryRun=All")
                        && earlier.body == r.body))
        );
        plan.stage().await.unwrap();
        assert!(
            t.api
                .take()
                .iter()
                .all(|r| r.method == Method::GET || r.path.ends_with("/selfsubjectreviews"))
        );
        assert!(t.fake.app(&t.app).is_none());
        assert_eq!(
            t.switch(&plan).await.unwrap(),
            Published::Accepted { version: 1 }
        );
        assert_eq!(t.fake.app(&t.app), Some(t.route(&plan)));
        let probes = t.fake.probes();
        assert_eq!(probes.len(), 2);
        assert!(probes[0].signed_in && !probes[1].signed_in);
        assert!(probes.iter().all(|call| call.app == t.app
            && call.path == "/health"
            && call.version == sha256("first")));
        let calls = t.api.take();
        let job = calls
            .iter()
            .find(|r| r.path.ends_with("/jobs") && r.query.is_none())
            .unwrap()
            .json();
        let pod = &job["spec"]["template"];
        assert!(pod["metadata"]["labels"]["one.ever.co/app-gateway"].is_null());
        assert_eq!(pod["spec"]["automountServiceAccountToken"], false);
        assert!(pod["spec"]["volumes"].is_null());
        assert!(
            pod["spec"]["containers"][0]["args"]
                .to_string()
                .contains("10.1.2.1")
        );
    }
}

#[tokio::test]
async fn a_failed_or_unapproved_upgrade_leaves_the_old_policy_and_service_alone() {
    let t = Test::new(false).await;
    let old = t.plan("first").await.unwrap();
    let next = t.plan("second").await.unwrap();
    assert_ne!(old.candidate().upstream, next.candidate().upstream);
    assert_eq!(old.candidate().route.body, next.candidate().route.body);
    old.stage().await.unwrap();
    t.switch(&old).await.unwrap();
    next.stage().await.unwrap();
    t.state.lock().unwrap().fault = Fault::Open;
    assert!(t.switch(&next).await.is_err());
    assert_eq!(t.fake.app(&t.app), Some(t.route(&old)));
    assert_eq!(t.fake.probes().len(), 2);
    t.state.lock().unwrap().fault = Fault::None;
    t.fake.answer_next_publish(Published::Refused {
        reason: "approval".into(),
    });
    assert_eq!(
        t.switch(&next).await.unwrap(),
        Published::Refused {
            reason: "approval".into()
        }
    );
    assert_eq!(t.fake.app(&t.app), Some(t.route(&old)));
    assert_eq!(
        t.switch(&next).await.unwrap(),
        Published::Accepted { version: 2 }
    );
    assert_eq!(t.fake.app(&t.app), Some(t.route(&next)));
    // A rollback gets a new probe, never cached evidence.
    old.stage().await.unwrap();
    t.switch(&old).await.unwrap();
    assert_eq!(t.fake.app(&t.app), Some(t.route(&old)));
}

#[tokio::test]
async fn additive_policies_and_unsafe_dry_run_results_block_staging() {
    for mutate in [false, true] {
        let t = Test::new(false).await;
        let plan = t.plan("first").await.unwrap();
        {
            let mut state = t.state.lock().unwrap();
            state.fault = if mutate { Fault::Mutate } else { Fault::Extra };
        }
        assert!(plan.stage().await.is_err());
        assert!(!t.api.take().iter().any(|r| r.method == Method::POST
            && r.query.is_none()
            && matches!(
                r.json()["kind"].as_str(),
                Some("Service" | "HTTPRoute" | "Ingress")
            )));
        assert!(t.fake.app(&t.app).is_none());
    }
}

#[tokio::test]
async fn an_unenforced_cluster_never_starts_the_first_app_pod() {
    let t = Test::new(false).await;
    let plan = t.plan("first").await.unwrap();
    t.state.lock().unwrap().fault = Fault::Open;
    assert!(matches!(plan.stage().await, Err(TargetError::Invalid(_))));
    let state = t.state.lock().unwrap();
    assert!(state.held.values().any(|o| o["kind"] == "Job"
        && o["spec"]["template"]["spec"]["containers"][0]["args"][2] == "ever-app-gateway"));
    assert!(!state.held.values().any(|o| o["kind"] == "Deployment"
        && o["metadata"]["namespace"] == plan.candidate().namespace.name));
}

#[tokio::test]
async fn deployment_or_listener_drift_blocks_publication() {
    let t = Test::new(false).await;
    let plan = t.plan("first").await.unwrap();
    plan.stage().await.unwrap();
    t.state.lock().unwrap().fault = Fault::Collocate;
    assert!(t.switch(&plan).await.is_err());
    assert!(t.fake.probes().is_empty());
    t.state.lock().unwrap().fault = Fault::Drift;
    assert!(t.switch(&plan).await.is_err());
    assert_eq!(t.fake.probes().len(), 2);
    assert!(t.fake.app(&t.app).is_none());
}

#[tokio::test]
async fn target_mode_untrusted_values_and_alternate_routes_are_refused_before_any_api_write() {
    let mut t = Test::new(false).await;
    for mode in [GatewayMode::Off, GatewayMode::Shadow] {
        t.wish.mode = mode;
        assert!(t.plan("first").await.is_err());
    }
    t.wish.mode = GatewayMode::On;
    t.gateway.policy_key["d"] = json!("fake");
    t.wish.policy_key = t.gateway.policy_key.clone();
    assert!(t.plan("first").await.is_err());
    t.gateway.policy_key.as_object_mut().unwrap().remove("d");
    t.wish.policy_key = t.gateway.policy_key.clone();
    t.gateway.control_host = "test.example.org\n tls off".into();
    assert!(t.plan("first").await.is_err());
    t.gateway.control_host = "test.example.org".into();
    t.workload.routes[0].auth = RouteAuth::None;
    assert!(t.plan("first").await.is_err());
    t.workload.routes[0].auth = RouteAuth::App;
    t.workload.routes.push(t.workload.routes[0].clone());
    assert!(t.plan("first").await.is_err());
    t.workload.routes.pop();
    t.workload
        .cluster_objects
        .push(json!({"kind":"Service","spec":{"type":"LoadBalancer"}}));
    assert!(t.plan("first").await.is_err());
    t.workload.cluster_objects.clear();
    t.target.workspace = Some(WorkspaceId::new());
    assert!(t.plan("first").await.is_err());
    assert!(t.api.take().is_empty());
}

#[tokio::test]
async fn absent_contracts_public_policy_and_mismatched_destination_are_not_promotable() {
    let t = Test::new(false).await;
    let plan = t.plan("first").await.unwrap();
    let mut route = t.route(&plan);
    assert!(
        plan.promote(&route, "approval", &AppProbes::new(), &t.publishers)
            .await
            .is_err()
    );
    assert!(
        plan.promote(&route, "approval", &t.probes, &GatewayApps::new())
            .await
            .is_err()
    );
    assert!(
        plan.promote(&route, "", &t.probes, &t.publishers)
            .await
            .is_err()
    );
    route.access.default = DefaultAccess::Public;
    assert!(
        plan.promote(&route, "approval", &t.probes, &t.publishers)
            .await
            .is_err()
    );
    route.access.default = DefaultAccess::Members;
    route.upstream = AppUpstream::Service("http://notes.default:8080".into());
    assert!(
        plan.promote(&route, "approval", &t.probes, &t.publishers)
            .await
            .is_err()
    );
    assert!(t.api.take().is_empty());
}

#[tokio::test]
async fn admission_cannot_add_sidecars_exposed_ports_or_proxy_overrides() {
    for ingress in [false, true] {
        let t = Test::new(ingress).await;
        let plan = t.plan("first").await.unwrap();
        let route = &plan.candidate().route;
        let mut live = route.body.clone();
        live["metadata"]["annotations"]["nginx.ingress.kubernetes.io/configuration-snippet"] =
            json!("changed");
        assert!(admission::verify(route, &live).is_err());
        if ingress {
            live = route.body.clone();
            live["spec"]["defaultBackend"] = json!({"service":{"name":"web"}});
        } else {
            live = route.body.clone();
            live["spec"]["rules"][0]["filters"] = json!([{"type":"RequestMirror"}]);
        }
        assert!(admission::verify(route, &live).is_err());
        for manifest in &plan.candidate().resources {
            match manifest.info.kind {
                "Service" => {
                    let mut changed = manifest.body.clone();
                    changed["spec"]["externalIPs"] = json!(["192.0.2.1"]);
                    assert!(admission::verify(manifest, &changed).is_err());
                }
                "Deployment" => {
                    let mut changed = manifest.body.clone();
                    changed["spec"]["template"]["spec"]["containers"][0]["ports"][0]["hostPort"] =
                        json!(3000);
                    assert!(admission::verify(manifest, &changed).is_err());
                    let mut changed = manifest.body.clone();
                    changed["spec"]["template"]["spec"]["initContainers"] =
                        json!([{"name":"injected"}]);
                    assert!(admission::verify(manifest, &changed).is_err());
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn host_reports_need_fresh_proof_and_a_second_exposed_service_is_refused() {
    let t = Test::new(false).await;
    let plan = t.plan("first").await.unwrap();
    plan.stage().await.unwrap();
    let report = plan.check_host().await;
    assert_eq!(report.serving.as_ref(), Some(&t.wish.digest));
    assert!(report.private_network && report.healthy && report.waiting.is_none());
    for fault in [Fault::Exposed, Fault::Open, Fault::Extra, Fault::WrongProbe] {
        t.state.lock().unwrap().fault = fault;
        let denied = plan.check_host().await;
        assert!(!denied.private_network && !denied.healthy && denied.waiting.is_some());
        assert!(t.switch(&plan).await.is_err());
    }
    assert!(t.fake.app(&t.app).is_none());
    assert!(t.fake.probes().is_empty());
}

struct PublicProbe;
#[async_trait::async_trait]
impl ever_one_app_gateway_api::AppProbe for PublicProbe {
    async fn call(
        &self,
        _: &ProbeCall,
    ) -> Result<ever_one_app_gateway_api::ProbeResult, ever_one_core::OneError> {
        Ok(ever_one_app_gateway_api::ProbeResult {
            status: 200,
            milliseconds: 1,
            body_sha256: "0".repeat(64),
        })
    }
}

#[tokio::test]
async fn accepting_a_request_without_a_session_blocks_promotion() {
    let t = Test::new(false).await;
    let plan = t.plan("first").await.unwrap();
    plan.stage().await.unwrap();
    let probes = AppProbes::new();
    probes.install(Arc::new(PublicProbe)).unwrap();
    let result = plan
        .promote(&t.route(&plan), "approval", &probes, &t.publishers)
        .await;
    assert!(matches!(result, Err(TargetError::Invalid(_))));
    assert!(t.fake.app(&t.app).is_none());
}

#[tokio::test]
async fn only_the_attached_account_may_receive_bindings_and_retained_revisions_count_for_quota() {
    let t = Test::new(false).await;
    let mut old = t.plan("first").await.unwrap();
    old.limits = true;
    old.quota = true;
    t.state.lock().unwrap().fault = Fault::WrongAccount;
    assert!(old.stage().await.is_err());
    assert!(t.state.lock().unwrap().held.is_empty());
    t.state.lock().unwrap().fault = Fault::None;
    old.stage().await.unwrap();
    let mut next = t.plan("second").await.unwrap();
    next.limits = true;
    next.quota = true;
    next.stage().await.unwrap();
    let calls = t.api.take();
    let quotas: Vec<_> = calls
        .iter()
        .filter(|r| {
            r.method == Method::PATCH && !r.query.as_deref().unwrap_or_default().contains("dryRun")
        })
        .map(Recorded::json)
        .collect();
    assert_eq!(quotas.len(), 2);
    assert_eq!(quotas[0]["spec"]["hard"]["pods"], "3");
    assert_eq!(quotas[1]["spec"]["hard"]["pods"], "5");
    assert_eq!(quotas[1]["spec"]["hard"]["services.nodeports"], "0");
    assert_eq!(
        calls
            .iter()
            .filter(|r| r.path.ends_with("/rolebindings")
                && r.method == Method::POST
                && r.query.is_none()
                && r.json()["roleRef"]["name"] == "ever-one-workloads")
            .count(),
        2
    );
}
