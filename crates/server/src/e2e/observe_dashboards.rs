//! Spec 037 / H16 (decisions 23–24): every built-in dashboard renders on the assembled app with its
//! variables filled in; a custom dashboard is written, listed, exported, imported as another,
//! changed and removed; a reader cannot write one; the metrics query answers the workspace's series
//! only.

use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_metrics_api::batch::minute_of;
use ever_one_metrics_api::{Aggregate, MetricBatch, MetricSample, MetricsStores, Unlimited};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{app_with, unique};

fn sample(ws: WorkspaceId, name: &str, labels: &[(&str, &str)], v: f64) -> MetricSample {
    MetricSample {
        workspace: ws,
        name: name.into(),
        labels: labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
        value: Aggregate::one(v),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboards_render_and_a_custom_one_round_trips() {
    let Some(app) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("dashboards")).await;
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Dashboards {}", unique("t")) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("dash-{}", unique("p")), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project_id = project["id"].as_str().unwrap().to_owned();
    let store = app
        .assembled
        .composition
        .host
        .resources()
        .get::<MetricsStores>()
        .unwrap()
        .get()
        .expect("the pg store");
    let at = minute_of(OffsetDateTime::now_utc()) - time::Duration::minutes(3);
    let scope: &[(&str, &str)] = &[
        ("project", &project_id),
        ("resource", "res_dash"),
        ("process", "web"),
        ("node", "srv_dash"),
    ];
    store
        .write(
            &MetricBatch {
                node: None,
                at,
                samples: vec![
                    sample(ws, "proc_cpu_percent", scope, 42.0),
                    sample(ws, "node_cpu_percent", &[("node", "srv_dash")], 12.0),
                    sample(WorkspaceId::new(), "proc_cpu_percent", scope, 99.0),
                ],
            },
            &Unlimited,
        )
        .await
        .unwrap();

    // Every built-in dashboard renders, each panel with an answer.
    let (status, list) = owner
        .call(Method::GET, "/v1/observe/dashboards", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let builtin = list["builtin"].as_array().unwrap();
    assert_eq!(builtin.len(), 6, "{list}");
    let vars = json!({ "node": "srv_dash", "resource": "res_dash", "project": project_id });
    for d in builtin {
        let id = d["id"].as_str().unwrap();
        let (status, rendered) = owner
            .call(
                Method::POST,
                &format!("/v1/observe/dashboards/{id}/render"),
                Some(json!({ "vars": vars })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{id}: {rendered}");
        let panels = rendered["panels"].as_array().unwrap();
        assert!(!panels.is_empty(), "{id}");
        for p in panels {
            assert!(p["result"].is_object(), "{id}: {p}");
        }
    }
    let (_, node) = owner
        .call(
            Method::POST,
            "/v1/observe/dashboards/node/render",
            Some(json!({ "vars": { "node": "srv_dash" } })),
        )
        .await;
    let cpu = node["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["query"]["series"] == "node_cpu_percent")
        .unwrap();
    let values: Vec<f64> = cpu["result"]["series"][0]["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["value"].as_f64())
        .collect();
    assert!(values.contains(&12.0), "{cpu}");

    // The metrics query: the workspace's series only.
    let (status, answer) = owner
        .call(
            Method::POST,
            "/v1/observe/metrics/query",
            Some(json!({
                "series": "proc_cpu_percent", "agg": "max",
                "matchers": [{ "label": "project", "value": project_id }],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let most = answer["series"][0]["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["value"].as_f64())
        .fold(f64::MIN, f64::max);
    assert!(
        (most - 42.0).abs() < 1e-9,
        "not the other workspace's 99: {answer}"
    );
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/observe/metrics/query",
            Some(json!({ "series": "nope_total" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    // A custom dashboard of the project.
    let mine = json!({
        "name": "Shop", "project": project_id, "vars": ["resource"],
        "panels": [{
            "title": "CPU", "view": "line",
            "query": { "series": "proc_cpu_percent", "matchers": [{ "label": "resource", "value": "$resource" }] },
            "thresholds": [{ "value": 90.0, "severity": "critical" }],
        }],
    });
    let (status, made) = owner
        .call(Method::POST, "/v1/observe/dashboards", Some(mine.clone()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("dsh_"));
    let (status, _) = owner
        .call(Method::POST, "/v1/observe/dashboards", Some(mine.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "a name once per project");
    let mut elsewhere = mine.clone();
    elsewhere["project"] = json!("prj_01notthisworkspaces0000000");
    let (status, _) = owner
        .call(Method::POST, "/v1/observe/dashboards", Some(elsewhere))
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a project of the workspace only"
    );
    let mut too_many = mine.clone();
    too_many["panels"] = Value::Array(vec![mine["panels"][0].clone(); 31]);
    let (status, _) = owner
        .call(Method::POST, "/v1/observe/dashboards", Some(too_many))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "at most 30 panels");

    let (status, rendered) = owner
        .call(
            Method::POST,
            &format!("/v1/observe/dashboards/{id}/render"),
            Some(json!({ "vars": { "resource": "res_dash" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rendered}");
    assert!(
        rendered["panels"][0]["result"]["series"][0].is_object(),
        "{rendered}"
    );

    // Exported, imported as another, changed, removed.
    let (status, exported) = owner
        .call(
            Method::GET,
            &format!("/v1/observe/dashboards/{id}/export"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    assert!(exported.get("id").is_none(), "{exported}");
    // The panels as stored: the query's defaults are written out.
    assert_eq!(
        exported["panels"],
        json!([{
            "title": "CPU", "view": "line",
            "query": {
                "series": "proc_cpu_percent", "agg": "avg",
                "matchers": [{ "label": "resource", "op": "eq", "value": "$resource" }],
                "group_by": [],
            },
            "thresholds": [{ "value": 90.0, "severity": "critical" }],
        }]),
        "{exported}"
    );
    let mut imported = exported.clone();
    imported["name"] = json!("Shop copy");
    let (status, copy) = owner
        .call(Method::POST, "/v1/observe/dashboards", Some(imported))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{copy}");
    assert_eq!(
        copy["project"],
        Value::Null,
        "an import is the workspace's unless it says"
    );
    let mut changed = exported;
    changed["name"] = json!("Shop CPU");
    let (status, updated) = owner
        .call(
            Method::PUT,
            &format!("/v1/observe/dashboards/{id}"),
            Some(changed),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "Shop CPU");
    let (_, list) = owner
        .call(
            Method::GET,
            &format!("/v1/observe/dashboards?project={project_id}"),
            None,
        )
        .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 2, "{list}");

    // A reader reads and renders, and writes nothing.
    let (status, issued) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "viewer", "scopes": ["observe:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut reader = app.client();
    reader.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    let (status, _) = reader
        .call(Method::GET, &format!("/v1/observe/dashboards/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = reader
        .call(Method::POST, "/v1/observe/dashboards", Some(mine))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = reader
        .call(
            Method::DELETE,
            &format!("/v1/observe/dashboards/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = owner
        .call(
            Method::DELETE,
            &format!("/v1/observe/dashboards/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = owner
        .call(Method::GET, &format!("/v1/observe/dashboards/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
