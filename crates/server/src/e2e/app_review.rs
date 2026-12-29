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
        apps.review(&route, release).await.unwrap().request.as_ref(),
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
}
