//! Opt-in assembled controller test. A real package, database, HTTP actions,
//! browser session, journal and program engine. Only the registered connection,
//! existing host allocation, node and gateway use isolated test providers.
use super::{App, Client, app, app_with, full_key, keyed, pipeline, unique};
use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use ever_one_app_gateway_api::{
    AppProbes, AppPublisher, AppRef, AppRoute, AppState, AppUpstream, GatewayApps, GatewayWish,
    Published,
    apps::{ReleaseReview, ReviewedApp},
};
use ever_one_app_release::registry::WorkspaceRelease;
use ever_one_app_target_api::{
    Bound, ObservedTarget, PrivateAppHost, PrivateAppHosts, Request, Target,
};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::{
    workload::sha256,
    workload_target::{TargetError, TargetKind},
};
use ever_one_edge_api::{EdgeNames, HostOwner, RouteHosts, RouteNames, RouteOwner};
use ever_one_image_registry_api::{RegistryReader, RegistryReaders};
use ever_one_plugin_api::PluginId;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Default)]
struct Effects {
    rights: Arc<AtomicUsize>,
    staged: Arc<AtomicUsize>,
    verified: Arc<AtomicUsize>,
    published: Arc<AtomicUsize>,
}

#[async_trait]
impl PrivateAppHost for Effects {
    fn kind(&self) -> TargetKind {
        TargetKind::Node
    }
    async fn plan(&self, request: Request<'_>) -> Result<Bound, TargetError> {
        assert_eq!(request.installation.wish.target, request.target.id);
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl Target for Effects {
    fn upstream(&self) -> AppUpstream {
        AppUpstream::Port(8080)
    }
    fn fingerprint(&self) -> String {
        sha256("plan")
    }
    async fn stage(&self) -> Result<(), TargetError> {
        self.staged.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        _: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        assert!(self.verified.load(Ordering::SeqCst) > 0);
        publishers
            .get()
            .unwrap()
            .publish(route, request)
            .await
            .map_err(|_| TargetError::Invalid("confirmation withdrawn".into()))
    }
}

#[async_trait]
impl ObservedTarget for Effects {
    async fn uploaded(&self) -> Result<bool, TargetError> {
        Ok(self.staged.load(Ordering::SeqCst) > 0)
    }
    async fn verify(&self, _: &AppRoute, _: &AppProbes) -> Result<(), TargetError> {
        self.verified.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl AppPublisher for Effects {
    async fn review(
        &self,
        route: &AppRoute,
        review: ReleaseReview,
    ) -> Result<ReviewedApp, OneError> {
        assert_eq!(route.app.environment, "development");
        assert!(!review.program.is_empty());
        let publishers = GatewayApps::new();
        publishers.install(Arc::new(self.clone()))?;
        Ok(ReviewedApp {
            publishers,
            request: Some("approved".into()),
        })
    }
    async fn private_probes(&self, _: &GatewayWish) -> Result<AppProbes, OneError> {
        // The first pass has the deployment decision, but no rights yet.
        if self.rights.fetch_add(1, Ordering::SeqCst) == 0 {
            assert_eq!(self.staged.load(Ordering::SeqCst), 0);
            return Err(OneError::forbidden("rights pending"));
        }
        let probes = AppProbes::new();
        probes.install(Arc::new(ever_one_app_gateway_api::fake::FakeGateway::new()))?;
        Ok(probes)
    }
    async fn publish(&self, _: &AppRoute, request: Option<&str>) -> Result<Published, OneError> {
        assert_eq!(request, Some("approved"));
        self.published.fetch_add(1, Ordering::SeqCst);
        Ok(Published::Accepted { version: 1 })
    }
    async fn private_confirmation(&self, _: &GatewayWish) -> Result<Option<u64>, OneError> {
        Ok((self.published.load(Ordering::SeqCst) > 0).then_some(1))
    }
    async fn withdraw(&self, _: &AppRef, _: u16) -> Result<(), OneError> {
        Err(OneError::forbidden("withdraw"))
    }
    async fn told(&self, _: &AppRef, _: AppState) -> Result<(), OneError> {
        Err(OneError::forbidden("state"))
    }
}

struct Names(HostOwner);
#[async_trait]
impl RouteNames for Names {
    fn settings(&self) -> ever_one_edge_api::EdgeSettings {
        ever_one_edge_api::EdgeSettings::default()
    }
    async fn hosts(&self, _: &RouteOwner, _: &[String]) -> Result<RouteHosts, OneError> {
        Err(OneError::forbidden("allocation"))
    }
    async fn generated_host(&self, owner: &RouteOwner) -> Result<Option<String>, OneError> {
        assert_eq!(owner.resource, self.0.resource);
        Ok(Some("service.example.com".into()))
    }
    async fn owners_of(&self, host: &str) -> Result<Vec<HostOwner>, OneError> {
        assert_eq!(host, "service.example.com");
        Ok(vec![self.0.clone()])
    }
}

async fn post(client: &mut Client, path: &str, input: &Value, expected: StatusCode) -> Value {
    let (status, result) = client.call(Method::POST, path, Some(input.clone())).await;
    assert_eq!(status, expected, "{path} {result}");
    result
}

async fn setup(owner: &mut Client) -> (WorkspaceId, Value, Value, Value) {
    let ws = post(
        owner,
        "/v1/teams",
        &json!({"name":format!("Private {}",pipeline::tag())}),
        StatusCode::CREATED,
    )
    .await;
    let project = post(
        owner,
        "/v1/projects",
        &json!({"kind":"app","name":format!("private-{}",pipeline::tag())}),
        StatusCode::CREATED,
    )
    .await;
    let target = post(
        owner,
        "/v1/compute/targets",
        &json!({"kind":"fake","name":"private-app"}),
        StatusCode::CREATED,
    )
    .await;
    let resource = post(
        owner,
        "/v1/resources",
        &json!({
            "project":project["slug"],"environment":"development","kind":"app","name":"service",
            "spec":{"image":"registry.example.com/acme/service:1.0"},
            "placement":{"target":target["id"]}
        }),
        StatusCode::CREATED,
    )
    .await;
    (
        ws["id"].as_str().unwrap().parse().unwrap(),
        project,
        target,
        resource,
    )
}

fn settings(
    workspace: WorkspaceId,
    project: &Value,
    target: &str,
    pins: &WorkspaceRelease<'_>,
) -> Value {
    let gateway = sha256("gateway");
    let installation = json!({
        "wish":{"gateway":"gtw_test","workspace":workspace,"target":target,
            "home_host":"apps.example.com","form":"server","place":"yours","mode":"on",
            "digest":gateway,"policy_key":{"kty":"EC","crv":"P-256","x":"A".repeat(43),"y":"A".repeat(43)}},
        "image":{"registry":"registry.example.com","repository":"gateway","digest":gateway},
        "owner":"cp_1","settings":{"kind":"node","home":{"workspace":workspace,
             "project":project["id"],"environment":"env_home","resource":"res_home"}}
    });
    let package = pins.package.split_once('@').unwrap().0;
    json!({"deployments":{"private_app_gateways":[
        {"installation":installation,"package_repository":package},
        {"installation":installation,"package_repository":"registry.example.com/acme/another"}
    ]}})
}

async fn drive(app: &App, owner: &mut Client, resource: &str) {
    let (status, programs) = owner
        .call(
            Method::GET,
            &format!("/v1/programs?subject={resource}&status=active"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    for p in programs.as_array().unwrap() {
        app.drive_program(p["id"].as_str().unwrap()).await;
    }
}

/// Exercise the installed router and One over loopback HTTP. Keep the
/// registry's test grant and the API key out of the other processes.
struct Cli<'a> {
    base: String,
    key: &'a str,
    router: std::ffi::OsString,
}

impl<'a> Cli<'a> {
    async fn serve(app: &App, key: &'a str) -> Option<Self> {
        let router = std::env::var_os("EVER_TEST_APP_ROUTER")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router_api = app.assembled.router.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router_api).await;
        });
        Some(Self { base, key, router })
    }
    async fn invoke(&self, input: &Value, plan: Option<&str>, exit: i32) -> Value {
        let field = |k: &str| input[k].as_str().unwrap();
        let (repository, digest) = field("package").split_once('@').unwrap();
        let (_, signature) = field("signature").split_once('@').unwrap();
        let mut cmd = tokio::process::Command::new(&self.router);
        cmd.env_clear()
            .env("HOME", std::env::var_os("HOME").unwrap())
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("ONE_URL", &self.base)
            .env("ONE_API_KEY", self.key)
            .args([
                "one",
                "install",
                field("source"),
                "--resource",
                field("resource"),
                "--private-workspace",
                field("workspace_id"),
                "--publisher-key",
                "publisher.pem",
                "--registry",
                repository,
                "--digest",
                digest,
                "--signature-digest",
                signature,
                "--json",
            ]);
        if let Some(hash) = plan {
            cmd.args(["--approve-plan", hash]);
        } else {
            cmd.arg("--dry-run");
        }
        let result = cmd.output().await.unwrap();
        let out = String::from_utf8(result.stdout).unwrap();
        assert!(!out.contains(self.key));
        assert_eq!(result.status.code(), Some(exit), "{out}");
        serde_json::from_str(&out).unwrap()
    }
}

async fn place(api: &mut Client, request: &Value, cli: Option<&Cli<'_>>) -> (String, Value) {
    let url = "/v1/actions/deployments.bundle";
    let plan = post(api, url, &json!({"input":request}), StatusCode::OK).await;
    assert_eq!(plan["status"], "planned", "{plan}");
    assert_eq!(plan["requires_browser"], true);
    assert_eq!(plan["selection"], *request);
    let mut order = request.clone();
    order["approve_plan"] = json!(sha256("different"));
    post(api, url, &json!({"input":order}), StatusCode::CONFLICT).await;
    order["approve_plan"] = plan["plan"].clone();
    let placed = if let Some(cli) = cli {
        let dry = cli.invoke(request, None, 0).await;
        assert_eq!(dry["status"], "planned");
        assert_eq!(dry["plan"], plan["plan"]);
        assert_eq!(dry["image"], plan["image"]);
        assert_eq!(dry["signature"], request["signature"]);
        let refused = cli.invoke(request, Some(&sha256("different")), 2).await;
        assert_eq!(refused["status"], "refused");
        cli.invoke(request, plan["plan"].as_str(), 0).await
    } else {
        post(api, url, &json!({"input":order}), StatusCode::OK).await
    };
    assert_eq!(placed["replayed"], false, "{placed}");
    let res = order.as_object_mut().unwrap().remove("resource").unwrap();
    let path = format!("/v1/deployments/resources/{}/bundle", res.as_str().unwrap());
    let repeat = post(api, &path, &order, StatusCode::OK).await;
    assert_eq!(repeat["deployment"], placed["deployment"]);
    assert_eq!(repeat["replayed"], true);
    (
        placed["deployment"].as_str().unwrap().to_owned(),
        plan["plan"].clone(),
    )
}

#[cfg(feature = "plugin-app-studio")]
async fn read_access(app: &App, owner: &mut Client, api: &mut Client, request: &Value, id: &str) {
    let subject = json!({"workspace_id":request["workspace_id"],"resource":request["resource"],"deployment":id});
    let read = "/v1/app-studio/rights";
    let write = "/v1/app-studio/rights/seen";
    post(api, read, &subject, StatusCode::FORBIDDEN).await;
    let page = post(owner, read, &subject, StatusCode::OK).await;
    assert_eq!(page["seen"], false);
    assert_eq!(page["subject"], subject);
    assert!(page["app_id"].as_str().unwrap().starts_with("app_"));
    assert!(page["lines"].as_array().is_some_and(|lines| {
        !lines.is_empty()
            && lines
                .iter()
                .all(|r| r["sentence"].is_string() && r["purposes"].is_array())
    }));
    let receipt = json!({"subject":subject,"rights_hash":page["rights_hash"],
        "package":page["package"],"placement_hash":page["placement_hash"]});
    post(api, write, &receipt, StatusCode::FORBIDDEN).await;
    owner.csrf = false;
    post(owner, write, &receipt, StatusCode::FORBIDDEN).await;
    owner.csrf = true;
    let (status, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK);
    let account = me["account"]["id"].as_str().unwrap();
    sqlx::query("UPDATE one_sessions SET created_at=now()-INTERVAL '1 hour' WHERE account_id=$1")
        .bind(account)
        .execute(app.inspect())
        .await
        .unwrap();
    post(owner, write, &receipt, StatusCode::FORBIDDEN).await;
    sqlx::query("UPDATE one_sessions SET created_at=now() WHERE account_id=$1")
        .bind(account)
        .execute(app.inspect())
        .await
        .unwrap();
    for field in ["rights_hash", "placement_hash", "package"] {
        let mut changed = receipt.clone();
        changed[field] = json!(sha256("changed"));
        post(owner, write, &changed, StatusCode::CONFLICT).await;
    }
    assert_eq!(
        post(owner, read, &subject, StatusCode::OK).await["seen"],
        false
    );
    for first in [true, false] {
        let recorded = post(owner, write, &receipt, StatusCode::OK).await;
        assert_eq!(recorded["recorded"], first);
        assert_eq!(recorded["seen"], true);
        assert_eq!(recorded["subject"], subject);
    }
    let current = post(
        owner,
        "/v1/actions/app-studio.rights.get",
        &json!({"input":subject}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(current["seen"], true);
    assert_eq!(current["rights_hash"], page["rights_hash"]);
    let audit:Vec<Value>=sqlx::query_scalar("SELECT data FROM one_audit WHERE action='app-studio.rights_seen' AND data->>'deployment'=$1")
        .bind(id).fetch_all(app.inspect()).await.unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["rights_hash"], page["rights_hash"]);
    assert!(audit[0].get("lines").is_none());
}

async fn approve(owner: &mut Client, api: &mut Client, request: &Value, id: &str) {
    let res = request["resource"].as_str().unwrap();
    let path = format!("/v1/deployments/resources/{res}/bundle/review");
    let mut decision =
        json!({"workspace_id":request["workspace_id"],"decision":"review","deployment":id});
    post(api, &path, &decision, StatusCode::FORBIDDEN).await;
    let review = post(owner, &path, &decision, StatusCode::OK).await;
    assert_eq!(review["selection"], *request);
    assert_eq!(review["confirmation"], "pending");
    assert!(
        review["rights"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty() && lines.iter().all(Value::is_string))
    );
    let original = decision.clone();
    decision["decision"] = json!("confirm");
    decision["hash"] = review["hash"].clone();
    decision["publisher"] = json!(sha256("wrong publisher"));
    post(owner, &path, &decision, StatusCode::FORBIDDEN).await;
    decision["publisher"] = request["publisher"].clone();
    decision["resource"] = json!(res);
    let url = "/v1/actions/deployments.bundle_review";
    let input = json!({"input":decision});
    post(api, url, &input, StatusCode::FORBIDDEN).await;
    assert_eq!(
        post(owner, url, &input, StatusCode::OK).await["status"],
        "confirmed"
    );
    let confirmed = post(owner, &path, &original, StatusCode::OK).await;
    assert_eq!(confirmed["confirmation"], "confirmed");
    assert_eq!(confirmed["hash"], review["hash"]);
}

pub(crate) async fn exercise(
    pem: &str,
    pins: WorkspaceRelease<'_>,
    registry: impl FnOnce(WorkspaceId) -> Arc<dyn RegistryReader>,
) {
    let first = app().await.unwrap();
    let mut owner = first.sign_in(&unique("bundle")).await;
    let (ws, project, target, web) = setup(&mut owner).await;
    let target = target["id"].as_str().unwrap();
    let resource = web["id"].as_str().unwrap();
    let key = full_key(&mut owner).await;
    let env: String =
        sqlx::query_scalar("SELECT environment_id FROM p_resources.resources WHERE id=$1")
            .bind(resource)
            .fetch_one(first.inspect())
            .await
            .unwrap();
    sqlx::query(
        "UPDATE p_compute.targets SET kind='node',health='healthy',health_at=now() WHERE id=$1",
    )
    .bind(target)
    .execute(first.inspect())
    .await
    .unwrap();
    drop(first);
    let app = app_with(
        "http://localhost:8970",
        settings(ws, &project, target, &pins),
    )
    .await
    .unwrap();
    owner.router = app.assembled.router.clone();
    let mut api = keyed(&app, &key);
    let host = &app.assembled.composition.host;
    let root = host.resources();
    let effects = Arc::new(Effects::default());
    root.get::<RegistryReaders>()
        .unwrap()
        .install(registry(ws))
        .unwrap();
    root.get::<EdgeNames>()
        .unwrap()
        .install(Arc::new(Names(HostOwner {
            workspace: ws,
            environment: env,
            resource: resource.to_owned(),
        })))
        .unwrap();
    host.resources_for(PluginId::new("target-node"))
        .get::<PrivateAppHosts>()
        .unwrap()
        .register(effects.clone())
        .unwrap();
    root.get::<GatewayApps>()
        .unwrap()
        .install(effects.clone())
        .unwrap();
    let request = json!({"workspace_id":ws,"resource":resource,"generation":web["generation"],"target":target,
        "source":format!("{}/releases/tag/{}",pins.source.repository(),pins.source.tag().unwrap()),
        "package":pins.package,"signature":pins.signature,"document":pins.document,"attachment":pins.attachment,"publisher":pins.publisher});
    post(
        &mut api,
        "/v1/actions/deployments.bundle",
        &json!({"input":request}),
        StatusCode::FORBIDDEN,
    )
    .await;
    post(
        &mut owner,
        "/v1/actions/app-document.signers.add",
        &json!({"input":{
        "workspace_id":ws,"name":"Example Publisher","fingerprint":pins.publisher,"public_key":pem,
        "valid_from":"2020-01-01T00:00:00Z","valid_until":"2099-01-01T00:00:00Z"}}),
        StatusCode::OK,
    )
    .await;
    let cli = Cli::serve(&app, &key).await;
    let (id, plan) = place(&mut api, &request, cli.as_ref()).await;
    for _ in 0..3 {
        drive(&app, &mut owner, resource).await;
    }
    assert_eq!(effects.staged.load(Ordering::SeqCst), 0);
    #[cfg(feature = "plugin-app-studio")]
    {
        read_access(&app, &mut owner, &mut api, &request, &id).await;
        assert_eq!(effects.staged.load(Ordering::SeqCst), 0);
    }
    approve(&mut owner, &mut api, &request, &id).await;
    let row = pipeline::settle(&app, &mut owner, resource, &id).await;
    assert_eq!(row["status"], "ready", "{row}");
    let current: String =
        sqlx::query_scalar("SELECT current_release_id FROM p_resources.resources WHERE id=$1")
            .bind(resource)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(row["releaseId"], current, "{row}");
    assert_eq!(row["triggerDetail"]["private_app"], true);
    let path = format!("/v1/deployments/resources/{resource}/bundle/review");
    post(
        &mut owner,
        &path,
        &json!({"workspace_id":ws,"deployment":id,"decision":"revoke"}),
        StatusCode::FORBIDDEN,
    )
    .await;
    if let Some(cli) = cli {
        let receipt = cli.invoke(&request, plan.as_str(), 0).await;
        assert_eq!(receipt["deployment"], id);
        assert_eq!(receipt["replayed"], true);
        eprintln!("private App CLI confirmed");
    }
    let mut again = request;
    again["approve_plan"] = plan;
    let url = "/v1/actions/deployments.bundle";
    let receipt = post(&mut api, url, &json!({"input":again}), StatusCode::OK).await;
    assert_eq!(receipt["deployment"], id);
    assert_eq!(receipt["replayed"], true);
    again["publisher"] = json!(sha256("changed"));
    post(
        &mut api,
        url,
        &json!({"input":again}),
        StatusCode::FORBIDDEN,
    )
    .await;
    let attempts:i64=sqlx::query_scalar("SELECT attempt FROM p_app_document.stages WHERE deployment_id=$1 AND stage='approved' AND state='done'")
        .bind(&id).fetch_one(app.inspect()).await.unwrap();
    assert!(attempts >= 2);
    assert_eq!(effects.staged.load(Ordering::SeqCst), 1);
    assert_eq!(effects.published.load(Ordering::SeqCst), 1);
}
