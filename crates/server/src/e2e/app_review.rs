//! An app release waits for a browser decision on the assembled server.
use axum::http::{Method, StatusCode};
use ever_one_app_gateway_api::apps::ReleaseReview;
use ever_one_app_gateway_api::{
    Access, AppRef, AppRoute, AppSignIn, AppUpstream, GatewayApps, PublicRoute, Published,
};
use ever_one_plugin_app_gateway::program::{Publish, State};
use ever_one_programs::{StartOptions, Starter};
use serde_json::{Value, json};

use super::{app, full_key, keyed, unique};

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
    check_private_probes(pool, apps.as_ref(), route, release, &gateway).await;
}

/// Use the real role-scoped provider with an installed-gateway report fixture.
/// Actual challenge/response over HTTP runs in the gateway server test suite.
async fn check_private_probes(
    pool: &sqlx::PgPool,
    apps: &dyn ever_one_app_gateway_api::AppPublisher,
    mut route: AppRoute,
    release: ReleaseReview,
    gateway: &str,
) {
    use ever_one_app_gateway_api::{Form, GatewayMode, GatewayWish, Place, ProbeCall, ProbeMethod};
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
    sqlx::query("UPDATE p_app_gateway.gateways SET removed_at=now() WHERE id=$1")
        .bind(gateway)
        .execute(pool)
        .await
        .unwrap();
    assert!(publisher.private_probes(&wish).await.is_err());
}
