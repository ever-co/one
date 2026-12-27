//! Spec 037 / H16 (the node's sink): a node's minute aggregates reach the metrics store. A
//! container's series are filed under the resource placed on that node, in its workspace, with the
//! workload's labels; the host's under the server's workspace; another server's samples for the
//! resource, and single readings, are not kept. An app's own series (decision 16) are filed the
//! same way, never under a `resource` or `node` label of the sample's own, and a replica's
//! dropped-series report becomes a `system` record of the resource. The edge's traffic (decision
//! 21): its series are filed under the route's resource with their host, and its top counts answer
//! `GET /v1/observe/traffic/top`; another server's counts are not kept.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_metrics_api::{Agg, MetricQuery, MetricsStores};
use ever_one_node_proto::NodeSinks;
use ever_one_node_proto::frame::{Event, MetricBatch, Minute, Sample, TrafficCount};
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::json;
use time::OffsetDateTime;

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

fn count(at_ms: u64, scope: &str, kind: &str, key: &str, count: u64) -> TrafficCount {
    TrafficCount {
        at_ms,
        scope: scope.into(),
        host: "shop.test".into(),
        kind: kind.into(),
        key: key.into(),
        count,
    }
}

fn minute_sample(at_ms: u64, name: &str, labels: &[(&str, &str)], value: f64) -> Sample {
    Sample {
        at_ms,
        name: name.into(),
        subject: if labels.is_empty() {
            String::new()
        } else {
            "c1".into()
        },
        value,
        labels: labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        minute: Some(Minute {
            min: value - 1.0,
            max: value + 1.0,
            last: value,
            count: 6,
        }),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nodes_minutes_are_filed_under_its_workloads_and_itself() {
    let scratch = std::env::temp_dir().join(format!("one-nodemetrics-{}", ulid::Ulid::new()));
    // The dropped-series record's message is a body, kept only when hosting bodies are (R79).
    let Some(app) = served_app(
        &scratch,
        json!({ "logs": { "retain_hosting_bodies": true } }),
    )
    .await
    else {
        return;
    };
    let mut owner = app.sign_in(&unique("nodemetrics")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        None,
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("nodemetrics-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web",
                "spec": { "image": "ghcr.io/acme/shop:1.4", "processes": [{ "name": "web" }] },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();
    let workspace: ever_one_core::WorkspaceId =
        sqlx::query_scalar::<_, String>("SELECT workspace_id FROM p_compute.targets WHERE id = $1")
            .bind(&target_id)
            .fetch_one(app.inspect())
            .await
            .unwrap()
            .parse()
            .unwrap();

    let resources = app.assembled.composition.host.resources();
    let sinks = resources.get::<NodeSinks>().unwrap();
    let store = resources
        .get::<MetricsStores>()
        .unwrap()
        .get()
        .expect("the pg store");
    let now = OffsetDateTime::now_utc();
    let minute_ms = u64::try_from(now.unix_timestamp() / 60 * 60 - 120).unwrap() * 1_000;
    let scope = format!("{environment}/{resource_id}");
    let workload = [
        ("scope", scope.as_str()),
        ("process", "web"),
        ("replica", "0"),
        ("release", "rel_01nodemetrics00000000000000"),
    ];
    let mut single = minute_sample(minute_ms, "proc_memory_bytes", &workload, 9.0);
    single.minute = None;
    sinks.metrics(
        &server_id,
        &MetricBatch {
            seq: 1,
            dropped: 0,
            samples: vec![
                minute_sample(minute_ms, "proc_cpu_percent", &workload, 42.0),
                minute_sample(minute_ms, "node_load1", &[], 1.5),
                single,
                minute_sample(
                    minute_ms,
                    "app_jobs_queued",
                    &[
                        workload[0],
                        workload[1],
                        workload[2],
                        ("queue", "mail"),
                        ("resource", "res_01notthisresource0000000"),
                        ("node", "srv_01notthisnode000000000000"),
                    ],
                    4.0,
                ),
                minute_sample(
                    minute_ms,
                    "edge_requests_rate",
                    &[
                        ("scope", scope.as_str()),
                        ("host", "shop.test"),
                        ("status_class", "2xx"),
                    ],
                    2.5,
                ),
            ],
            traffic: vec![
                count(minute_ms, &scope, "path", "/users/:id", 30),
                count(minute_ms, &scope, "path", "/", 12),
                count(minute_ms + 60_000, &scope, "path", "/users/42", 5),
                count(minute_ms, &scope, "referrer", "news.example", 4),
                count(
                    minute_ms,
                    "env_01nothere/res_01nothere",
                    "path",
                    "/elsewhere",
                    9,
                ),
            ],
        },
    );
    sinks.event(
        &server_id,
        &Event {
            kind: Event::APP_SERIES_DROPPED.into(),
            at_ms: minute_ms,
            task: None,
            data: json!({ "scope": scope, "process": "web", "replica": "0", "dropped": 12, "kept": 200 }),
        },
    );
    // Another server cannot file samples under this resource.
    sinks.metrics(
        "srv_01notthisservers00000000",
        &MetricBatch {
            seq: 1,
            dropped: 0,
            samples: vec![minute_sample(minute_ms, "proc_pids", &workload, 7.0)],
            traffic: vec![count(minute_ms, &scope, "path", "/stolen", 99)],
        },
    );
    let query = |series: &str| MetricQuery {
        workspace,
        series: series.into(),
        matchers: Vec::new(),
        from: now - time::Duration::minutes(10),
        to: now + time::Duration::minutes(1),
        step: Some(60),
        agg: Agg::Avg,
        group_by: Vec::new(),
    };
    let mut found = None;
    for _ in 0..crate::e2e::looks(250) {
        let result = store.query(&query("proc_cpu_percent")).await.unwrap();
        if let Some(series) = result.series.first() {
            found = Some(series.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let series = found.expect("the container's minute is kept");
    assert!((series.points[0].value - 42.0).abs() < 1e-9, "{series:?}");
    let kept = store
        .series(workspace, Some("proc_cpu_percent"), &[])
        .await
        .unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let labels: &BTreeMap<String, String> = &kept[0].labels;
    assert_eq!(labels["resource"], resource_id);
    assert_eq!(labels["environment"], environment);
    assert_eq!(labels["project"], project["id"].as_str().unwrap());
    assert_eq!(labels["process"], "web");
    assert_eq!(labels["release"], "rel_01nodemetrics00000000000000");
    assert_eq!(labels["node"], server_id);
    assert!(!labels.contains_key("scope"));
    let host = store.query(&query("node_load1")).await.unwrap();
    assert_eq!(
        host.series.len(),
        1,
        "the host's series under the server's workspace"
    );
    assert!(
        store
            .query(&query("proc_memory_bytes"))
            .await
            .unwrap()
            .series
            .is_empty(),
        "a single reading is not kept"
    );
    let app_series = store
        .series(workspace, Some("app_jobs_queued"), &[])
        .await
        .unwrap();
    assert_eq!(app_series.len(), 1, "{app_series:?}");
    let labels = &app_series[0].labels;
    assert_eq!(
        labels["resource"], resource_id,
        "the sink's resource, not the sample's"
    );
    assert_eq!(labels["node"], server_id);
    assert_eq!(labels["queue"], "mail");
    let mut report = None;
    for _ in 0..crate::e2e::looks(250) {
        report = sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT jsonb_build_object('message', message, 'level', level,
                                       'process_key', process_key, 'node_id', node_id,
                                       'attributes', attributes)
               FROM p_logs.lines WHERE resource_id = $1 AND source = 'system'",
        )
        .bind(&resource_id)
        .fetch_optional(app.inspect())
        .await
        .unwrap();
        if report.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let report = report.expect("the dropped series are a system record of the resource");
    assert_eq!(report["level"], "warn", "{report}");
    assert_eq!(report["process_key"], "web/0");
    assert_eq!(report["node_id"], server_id.as_str());
    assert_eq!(report["attributes"]["dropped"], 12);
    assert!(
        report["message"].as_str().unwrap().contains("12 series"),
        "{report}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        store
            .query(&query("proc_pids"))
            .await
            .unwrap()
            .series
            .is_empty(),
        "another server's samples are not kept"
    );

    // The edge's traffic: its series under the route's resource, with the host.
    let edge = store
        .series(workspace, Some("edge_requests_rate"), &[])
        .await
        .unwrap();
    assert_eq!(edge.len(), 1, "{edge:?}");
    assert_eq!(edge[0].labels["host"], "shop.test");
    assert_eq!(edge[0].labels["status_class"], "2xx");
    assert_eq!(edge[0].labels["resource"], resource_id);
    // Its top counts, summed by the hour; a raw id is a place's `:id`.
    let expected = json!([{ "key": "/users/:id", "count": 35 }, { "key": "/", "count": 12 }]);
    let mut paths = json!(null);
    for _ in 0..crate::e2e::looks(250) {
        let (status, answer) = owner
            .call(Method::GET, "/v1/observe/traffic/top?host=shop.test", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        paths = answer;
        if paths["items"] == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        paths["items"], expected,
        "{paths}: neither another server's count nor an unplaced workload's"
    );
    assert_eq!(paths["kind"], "path");
    let (status, referrers) = owner
        .call(
            Method::GET,
            "/v1/observe/traffic/top?host=shop.test&kind=referrer&limit=5",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{referrers}");
    assert_eq!(
        referrers["items"],
        json!([{ "key": "news.example", "count": 4 }])
    );
    let (status, _) = owner
        .call(
            Method::GET,
            "/v1/observe/traffic/top?host=shop.test&kind=ip",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let _ = std::fs::remove_dir_all(&scratch);
}
