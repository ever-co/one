//! Spec 037 / H16: a production app's public route gets an automatic uptime check of its readiness
//! path on the route's generated host; the check cannot be deleted, only its resource opted out,
//! which deletes it, and opting back in makes it again.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::jobs_scheduled::{placed, rolled_out};
use super::{app, unique};

const DIGEST: &str = "sha256:6666666666666666666666666666666666666666666666666666666666666666";

fn automatic(list: &Value) -> Vec<Value> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["auto"] == true)
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_production_route_gets_an_automatic_check_of_its_readiness_path() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("uptimeauto")).await;
    let (_team, project, target) = placed(&mut owner).await;
    let (status, web) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web",
                "spec": {
                    "image": format!("registry.ever.test/shop@{DIGEST}"),
                    "processes": [{
                        "name": "web",
                        "ports": [{ "name": "http", "port": 8080 }],
                        "probes": { "port": "http", "readiness": "/healthz" },
                    }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }],
                },
                "placement": { "target": target },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let resource = web["id"].as_str().unwrap().to_owned();
    rolled_out(&app, &mut owner, &resource).await;
    // The route's generated host, as the domains plugin gives it out.
    let (status, routes) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.routes",
            Some(json!({ "input": { "resource": resource } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{routes}");
    let host = routes[0]["generated"].as_str().unwrap().to_owned();

    // Opting the resource in (it is, by default) reconciles the workspace's automatic checks.
    let auto = format!("/v1/observe/uptime/auto/{resource}");
    let (status, set) = owner
        .call(Method::PUT, &auto, Some(json!({ "enabled": true })))
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    let made = automatic(&list);
    assert_eq!(made.len(), 1, "{list}");
    assert_eq!(made[0]["name"], "web/web (auto)");
    assert_eq!(made[0]["kind"], "http");
    assert_eq!(
        made[0]["config"]["url"],
        format!("https://{host}/healthz").as_str()
    );
    assert_eq!(made[0]["resource"], resource.as_str());
    let id = made[0]["id"].as_str().unwrap().to_owned();

    // It is not deleted; its resource is opted out instead.
    let (status, refused) = owner
        .call(Method::DELETE, &format!("/v1/observe/uptime/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let (status, _) = owner
        .call(Method::PUT, &auto, Some(json!({ "enabled": false })))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    assert!(automatic(&list).is_empty(), "{list}");
    let (_, off) = owner
        .call(Method::GET, "/v1/observe/uptime/auto", None)
        .await;
    assert_eq!(off["opted_out"], json!([resource]));

    // Back in: the next reconcile makes it again.
    let (status, _) = owner
        .call(Method::PUT, &auto, Some(json!({ "enabled": true })))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    assert_eq!(automatic(&list).len(), 1, "{list}");
}
