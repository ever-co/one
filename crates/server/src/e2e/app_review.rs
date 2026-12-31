//! An app release waits for a browser decision on the assembled server.
use axum::http::{Method, StatusCode};
use ever_one_app_gateway_api::apps::ReleaseReview;
use ever_one_app_gateway_api::{
    Access, AppRef, AppRoute, AppSignIn, AppUpstream, GatewayApps, PublicRoute, Published,
};
use ever_one_plugin_app_gateway::program::{Publish, State};
use ever_one_programs::{StartOptions, Starter};
use serde_json::{Value, json};

use ever_one_app_gateway_api::{AppProbes, GatewayWish};
use ever_one_app_release::private::{
    Destination, Target,
    testing::{Permit, container, document},
};
use ever_one_deploy_api::workload_target::{
    Subject, TargetError, TargetHealth, TargetKind, TargetRow,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use super::{app, full_key, keyed, unique};

#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-kubernetes",
    feature = "plugin-deployments"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_deployments_can_plan_private_target_work() {
    use ever_one_app_target_api::PrivateAppHosts;
    use ever_one_deploy_api::workload_target::TargetKind;
    use ever_one_plugin_api::PluginId;
    let Some(app) = app().await else { return };
    let hosts = |id| {
        app.assembled
            .composition
            .host
            .resources_for(PluginId::new(id))
            .get::<PrivateAppHosts>()
            .unwrap()
    };
    let deployments = hosts("deployments");
    for kind in [TargetKind::Node, TargetKind::Kubernetes] {
        assert!(deployments.supports(kind), "{kind:?}");
        for plugin in ["app-gateway", "resources", "target-node", "kubernetes"] {
            assert!(!hosts(plugin).supports(kind), "{kind:?} for {plugin}");
        }
    }
    for kind in [TargetKind::NodePool, TargetKind::Gitops, TargetKind::Fake] {
        assert!(!deployments.supports(kind));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_decision_applies_only_to_the_reviewed_app_route() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("app-review")).await;
    let suffix = ulid::Ulid::new().to_string().to_lowercase();
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({"name":format!("Review {suffix}")})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let ws = team["id"].as_str().unwrap().parse().unwrap();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({
                "name":format!("review-{}",&suffix[20..]), "kind":"app"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = project["slug"].as_str().unwrap();
    let (_, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let environment_id = envs
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "development")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let resources = app.assembled.composition.host.resources();
    let apps = resources.get::<GatewayApps>().unwrap().get().unwrap();
    let starter = resources.get::<Starter>().unwrap();
    // The test supplies a registered gateway and a real waiting program. Neither
    // starts a container nor contacts a customer target.
    let pool = app.inspect();
    let mut tx = pool.begin().await.unwrap();
    let gateway = format!("gtw_{suffix}");
    let target = format!("tgt_{suffix}");
    sqlx::query(
        "INSERT INTO p_app_gateway.gateways (id,workspace_id,target_id,form)
                 VALUES ($1,$2,$3,'server')",
    )
    .bind(&gateway)
    .bind(team["id"].as_str().unwrap())
    .bind(&target)
    .execute(&mut *tx)
    .await
    .unwrap();
    let program = starter
        .start::<Publish>(
            &mut tx,
            Some(&gateway),
            &State::new(gateway.clone(), 1),
            StartOptions {
                workspace: Some(ws),
                created_by: Some("system".into()),
                on_conflict: None,
            },
        )
        .await
        .unwrap()
        .id
        .to_string();
    tx.commit().await.unwrap();
    let release = ReleaseReview {
        environment_id,
        program,
        package: format!("sha256:{}", "a".repeat(64)),
        envelope: format!("sha256:{}", "b".repeat(64)),
    };
    let route = AppRoute {
        app: AppRef {
            workspace: ws,
            app: format!("app_{suffix}"),
            environment: "development".into(),
        },
        target,
        resource: None,
        host: "notes.apps.example.com".into(),
        upstream: AppUpstream::Inner("notes.inner.test".into()),
        access: Access {
            public_routes: vec![PublicRoute {
                path: "/api/*".into(),
                methods: None,
                token_only: false,
            }],
            ..Access::default()
        },
        rights: vec![
            serde_json::from_value(json!({"kind":"public_route","name":"/api/*"})).unwrap(),
        ],
        sign_in: AppSignIn::default(),
        closed_paths: Vec::new(),
        check_paths: vec!["/healthz".into()],
    };
    let review = apps.review(&route, release.clone()).await.unwrap();
    let id = review.request.unwrap();
    assert_eq!(
        apps.review(&route, release.clone())
            .await
            .unwrap()
            .request
            .as_ref(),
        Some(&id)
    );
    let publisher = review.publishers.get().unwrap();
    let path = format!("/v1/approvals/inbox/{id}");
    let (status, inbox) = owner.call(Method::GET, "/v1/approvals/inbox", None).await;
    assert_eq!(status, StatusCode::OK, "{inbox}");
    assert_eq!(inbox["items"][0]["id"], id);
    let (status, detail) = owner.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["payload"]["host"], route.host);
    assert_eq!(detail["payload"]["envelope"], release.envelope);
    let answer = json!({"decision":"approve", "version":detail["version"],
        "payload_hash":detail["payload_hash"], "bound_to":detail["bound_to"]});
    let key = full_key(&mut owner).await;
    let mut cli = keyed(&app, &key);
    assert_eq!(
        cli.call(Method::POST, &path, Some(answer.clone())).await.0,
        StatusCode::FORBIDDEN
    );
    let mut stale = answer.clone();
    stale["version"] = json!(2);
    assert_eq!(
        owner.call(Method::POST, &path, Some(stale)).await.0,
        StatusCode::CONFLICT
    );
    let (status, approved) = owner.call(Method::POST, &path, Some(answer)).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["state"], "approved");
    let mut changed = route.clone();
    changed.host = "wrong.apps.example.com".into();
    assert!(publisher.publish(&changed, Some(&id)).await.is_err());
    let outcome = publisher.publish(&route, Some(&id)).await.unwrap();
    assert!(
        matches!(outcome, Published::Accepted { version: 1 }),
        "{outcome:?}"
    );
    let (_, used) = owner.call(Method::GET, &path, None).await;
    assert_eq!(used["state"], "used");
    let saved: (Value, Option<Value>) =
        sqlx::query_as("SELECT access,proposed FROM p_app_gateway.apps WHERE gateway_id=$1")
            .bind(&gateway)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(saved.0, serde_json::to_value(&route.access).unwrap());
    assert_eq!(saved.1, None);
    check_private_probes(
        pool,
        &resources.get::<GatewayApps>().unwrap(),
        route,
        release,
        &gateway,
        &mut owner,
        project["id"].as_str().unwrap(),
    )
    .await;
}

/// Use the real role-scoped provider with an installed-gateway report fixture.
/// Actual challenge/response over HTTP runs in the gateway server test suite.
async fn check_private_probes(
    pool: &sqlx::PgPool,
    slot: &GatewayApps,
    mut route: AppRoute,
    release: ReleaseReview,
    gateway: &str,
    owner: &mut super::Client,
    project: &str,
) {
    use ever_one_app_gateway_api::{Form, GatewayMode, Place, ProbeCall, ProbeMethod};
    let apps = slot.get().unwrap();
    route.host = "private.apps.example.com".into();
    route.app.app.push_str("_private");
    route.resource = Some("res_private".to_owned());
    route.upstream = AppUpstream::Port(8080);
    route.access = Access::default();
    route.rights = Vec::new();
    let policy_key: Value = sqlx::query_scalar(
        "SELECT public_jwk FROM p_app_gateway.policy_keys
         WHERE workspace_id=$1 AND state='signing'",
    )
    .bind(route.app.workspace.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    let mut wish = GatewayWish {
        gateway: gateway.to_owned(),
        workspace: route.app.workspace,
        target: route.target.clone(),
        home_host: "home.apps.example.com".into(),
        form: Form::Server,
        place: Place::Yours,
        mode: GatewayMode::On,
        digest: format!("sha256:{}", "c".repeat(64)),
        policy_key,
    };
    let mut malformed = release.clone();
    malformed.envelope = "floating".to_owned();
    assert!(apps.review(&route, malformed).await.is_err());
    let bound = apps.review(&route, release.clone()).await.unwrap();
    assert!(bound.request.is_none());
    let publisher = bound.publishers.get().unwrap();
    assert!(publisher.private_probes(&wish).await.is_err());
    sqlx::query(
        "UPDATE p_app_gateway.gateways SET confirmed_version=policy_version, last_seen_at=now(),
         report=$2, control_key_jwk=$3 WHERE id=$1",
    )
    .bind(gateway)
    .bind(json!({"policy":{"stored":1},"program":{"digest":wish.digest}}))
    .bind(&wish.policy_key)
    .execute(pool)
    .await
    .unwrap();
    assert!(apps.private_probes(&wish).await.is_err());
    signed_admission(owner, slot, project, &wish, &release).await;
    let probes = publisher
        .private_probes(&wish)
        .await
        .unwrap()
        .get()
        .unwrap();
    let mut call = ProbeCall {
        app: route.app.clone(),
        version: release.package,
        path: "/healthz".into(),
        method: ProbeMethod::Get,
        signed_in: true,
    };
    assert!(probes.call(&call).await.is_err());
    call.version = release.envelope;
    call.path = "/unapproved".to_owned();
    assert!(probes.call(&call).await.is_err());
    wish.digest = format!("sha256:{}", "d".repeat(64));
    assert!(publisher.private_probes(&wish).await.is_err());
    wish.digest = format!("sha256:{}", "c".repeat(64));
    wish.gateway = "gtw_wrong".to_owned();
    assert!(publisher.private_probes(&wish).await.is_err());
    wish.gateway = gateway.to_owned();
    confirmation(pool, apps.as_ref(), publisher.as_ref(), &route, &wish).await;
    sqlx::query("UPDATE p_app_gateway.gateways SET removed_at=now() WHERE id=$1")
        .bind(gateway)
        .execute(pool)
        .await
        .unwrap();
    assert!(publisher.private_probes(&wish).await.is_err());
}

async fn confirmation(
    pool: &sqlx::PgPool,
    control: &dyn ever_one_app_gateway_api::AppPublisher,
    publisher: &dyn ever_one_app_gateway_api::AppPublisher,
    route: &AppRoute,
    wish: &GatewayWish,
) {
    // The operator's approval has already been checked. The empty rights
    // case here needs no decision. Exercise the gap between signing and
    // the gateway's actual acknowledgement.
    assert_eq!(publisher.private_confirmation(wish).await.unwrap(), None);
    let first = publisher.publish(route, None).await.unwrap();
    let Published::Accepted { version } = first else {
        panic!("expected a signed publication")
    };
    assert!(publisher.private_confirmation(wish).await.is_err());
    assert_eq!(publisher.publish(route, None).await.unwrap(), first);
    let current: i64 = sqlx::query_scalar(
        "UPDATE p_app_gateway.gateways SET confirmed_version=policy_version, last_seen_at=now(),
         report=jsonb_set(report,'{policy,stored}',to_jsonb(policy_version))
         WHERE id=$1 RETURNING policy_version",
    )
    .bind(&wish.gateway)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(u64::try_from(current).unwrap(), version);
    assert_eq!(
        publisher.private_confirmation(wish).await.unwrap(),
        Some(version)
    );
    let mut stale = wish.clone();
    stale.digest = format!("sha256:{}", "d".repeat(64));
    assert!(publisher.private_confirmation(&stale).await.is_err());
    let mut wrong_key = wish.clone();
    wrong_key.policy_key = json!({});
    assert!(publisher.private_confirmation(&wrong_key).await.is_err());

    // The policy has disabled this App. Even a stale resource row
    // claiming it is ready cannot override what the gateway received.
    control
        .told(&route.app, ever_one_app_gateway_api::AppState::Off)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE p_app_gateway.gateways SET confirmed_version=policy_version,
        report=jsonb_set(report,'{policy,stored}',to_jsonb(policy_version)) WHERE id=$1",
    )
    .bind(&wish.gateway)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE p_app_gateway.apps SET told_state='ready' WHERE gateway_id=$1 AND app_id=$2",
    )
    .bind(&wish.gateway)
    .bind(&route.app.app)
    .execute(pool)
    .await
    .unwrap();
    assert!(publisher.private_confirmation(wish).await.is_err());
    control
        .told(&route.app, ever_one_app_gateway_api::AppState::Deploying)
        .await
        .unwrap();
    control
        .told(&route.app, ever_one_app_gateway_api::AppState::Ready)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE p_app_gateway.gateways SET confirmed_version=policy_version,
        report=jsonb_set(report,'{policy,stored}',to_jsonb(policy_version)) WHERE id=$1",
    )
    .bind(&wish.gateway)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        publisher.private_confirmation(wish).await.unwrap(),
        Some(version)
    );
    sqlx::query("INSERT INTO p_app_gateway.local_changes
        (gateway_id,workspace_id,target_id,number,change_id,control_kid,entry)
        VALUES ($1,$2,$3,1,'hold','fixture',$4)")
        .bind(&wish.gateway).bind(wish.workspace.to_string()).bind(&wish.target)
        .bind(json!({"effect":{"action":"close","app":route.app.app,"environment":route.app.environment}}))
        .execute(pool).await.unwrap();
    assert!(publisher.private_confirmation(wish).await.is_err());
    sqlx::query("UPDATE p_app_gateway.apps SET closed_at=now() WHERE gateway_id=$1 AND app_id=$2")
        .bind(&wish.gateway)
        .bind(&route.app.app)
        .execute(pool)
        .await
        .unwrap();
    assert!(publisher.private_confirmation(wish).await.is_err());
    assert!(publisher.publish(route, None).await.is_err());
}

/// Use a real signed release and the server's scoped provider. The target records
/// admission only. A successful stage cannot change policy or spend a grant.
struct Stage(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Target for Stage {
    fn upstream(&self) -> AppUpstream {
        AppUpstream::Port(8080)
    }
    fn fingerprint(&self) -> String {
        ever_one_deploy_api::workload::sha256("stage")
    }
    async fn stage(&self) -> Result<(), TargetError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn promote(
        &self,
        _: &AppRoute,
        _: Option<&str>,
        _: &AppProbes,
        _: &GatewayApps,
    ) -> Result<Published, TargetError> {
        Err(TargetError::Invalid("no target attached".into()))
    }
}

async fn signed_admission(
    owner: &mut super::Client,
    apps: &GatewayApps,
    project: &str,
    wish: &GatewayWish,
    previous: &ReleaseReview,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut target = TargetRow::new(wish.target.clone(), TargetKind::Node, "test");
    target.workspace = Some(wish.workspace);
    target.health = TargetHealth::Healthy;
    let subject = Subject::new(
        wish.workspace,
        project,
        &previous.environment_id,
        "res_stage",
    );
    let app = AppRef {
        workspace: wish.workspace,
        app: "app_stage".into(),
        environment: "development".into(),
    };
    let text = document(8080, "/ready").replace("members", "signed-in");
    let signed = container(&text).unwrap();
    let plan = |host: &str| {
        signed
            .private_container(Destination {
                wish,
                target: &target,
                subject: &subject,
                app: &app,
                name: "notes",
                host,
                program: &previous.program,
            })
            .unwrap()
            .bind(Stage(calls.clone()))
            .unwrap()
    };
    let host = "stage.apps.example.com";
    let proposal = plan(host);
    let pin = proposal.proposal().clone();
    let lease = Arc::new(Permit::new(&pin, false));
    let pending = proposal.review(lease.clone(), apps).await.unwrap();
    let id = pending.question().unwrap();
    let path = format!("/v1/approvals/inbox/{id}");
    let (status, detail) = owner.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["payload"]["envelope"], pin.envelope);
    assert_eq!(detail["bound_to"], pin.package);
    assert_eq!(detail["payload"]["host"], host);
    assert_eq!(detail["payload"]["access"]["default"], "signed-in");
    assert!(pending.stage().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let answer = json!({"decision":"approve", "version":detail["version"],
        "payload_hash":detail["payload_hash"], "bound_to":detail["bound_to"]});
    let (status, reply) = owner.call(Method::POST, &path, Some(answer)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(
        plan("other.apps.example.com")
            .review(lease.clone(), apps)
            .await
            .is_err()
    );
    let _staged = pending.stage().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (_, after) = owner.call(Method::GET, &path, None).await;
    assert_eq!(after["state"], "approved");
    lease.expire();
    assert!(pending.stage().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
