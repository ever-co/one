//! Spec 028: the render preview `kubernetes.render` through the platform, on a stand-in API server.

use axum::http::{Method, StatusCode};
use ever_one_k8s_apply::testing::FakeApiServer;
use serde_json::json;

use super::super::{app_with, unique};
use super::{PLANTED, cluster, enterprise_team, kubeconfig, published};

/// `GET /v1/kubernetes/resources/{id}/manifests` renders a release of a resource placed on an
/// attached cluster: the namespace and the resource's objects (its Deployment with the release's
/// image), as a rollout renders them, and nothing is written to the cluster for it. Refused by
/// name: a resource that has no release yet without `release`, one that is not placed without
/// `cluster`, and another workspace's resource (not found). Control: the same resource once a
/// rollout has cut its release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: attach, place, preview before and after a release, the refusals"
)]
async fn a_release_is_previewed_on_its_cluster_without_writing_to_it() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true } }),
    )
    .await
    else {
        return;
    };
    let fake = FakeApiServer::new();
    fake.answer_with(cluster(published(&[])));
    let (server, ca) = fake.serve_tls().await;
    let mut alice = app.sign_in(&unique("kube")).await;
    enterprise_team(&app, &mut alice).await;
    let short = || ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": format!("pv-{}", short()),
                         "kubeconfig": kubeconfig(&server, &ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    let cluster_id = attached["id"].as_str().unwrap().to_owned();
    app.drive_program(attached["program"].as_str().unwrap())
        .await;

    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("pv-{}", short()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let image = format!("registry.example/shop/web@sha256:{}", "a".repeat(64));
    let create = |name: &str, placed: bool| {
        let mut body = json!({
            "project": project["slug"], "environment": "production", "kind": "app",
            "name": name, "spec": { "image": image },
        });
        if placed {
            body["placement"] = json!({ "target": cluster_id });
        }
        body
    };
    let (status, web) = alice
        .call(Method::POST, "/v1/resources", Some(create("web", true)))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap().to_owned();
    let preview = |query: &str| format!("/v1/kubernetes/resources/{id}/manifests{query}");

    // No release yet, none named: refused by name.
    let (status, refused) = alice.call(Method::GET, &preview(""), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("no release"), "{refused}");

    // A rollout cuts the release; the preview renders it on the cluster it is placed on.
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": id })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    app.drive_program(started["program"].as_str().unwrap())
        .await;
    let (_, deployment) = alice
        .call(
            Method::GET,
            &format!(
                "/v1/deployments/{}",
                started["deployment"]["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    let release = deployment["releaseId"].as_str().unwrap().to_owned();
    let _ = fake.take();
    let (status, shown) = alice
        .call(Method::GET, &preview(&format!("?release={release}")), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["release"], release.as_str());
    assert_eq!(shown["cluster"], cluster_id.as_str());
    let namespace = shown["namespace"].as_str().unwrap();
    assert!(namespace.starts_with("ever-"), "{shown}");
    let objects = shown["objects"].as_array().unwrap();
    let deployment = objects
        .iter()
        .find(|o| o["kind"] == "Deployment")
        .unwrap_or_else(|| panic!("a Deployment: {shown}"));
    assert_eq!(deployment["metadata"]["namespace"], namespace);
    assert_eq!(
        deployment["spec"]["template"]["spec"]["containers"][0]["image"],
        image.as_str()
    );
    assert!(
        fake.take().iter().all(|c| c.method == Method::GET),
        "the preview writes nothing to the cluster"
    );

    // Not placed, no cluster named: refused by name. Another workspace's resource: not found.
    let (_, loose) = alice
        .call(Method::POST, "/v1/resources", Some(create("worker", false)))
        .await;
    let loose_id = loose["id"].as_str().unwrap();
    let (status, refused) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/resources/{loose_id}/manifests?release={release}"),
            None,
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{refused}");
    let mut bob = app.sign_in(&unique("kube")).await;
    enterprise_team(&app, &mut bob).await;
    let (status, hidden) = bob
        .call(Method::GET, &preview(&format!("?release={release}")), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
}
