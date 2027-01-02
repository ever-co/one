//! What workloads that give no process a reach render to, recorded before spec 089 / H68
//! decision 12 let a helper's reach be its app alone (`fixtures/unlabelled.render.jsonl`): such a
//! workload renders exactly as it did. The namespace's own network policy is recorded beside
//! them: it changed by design in one place only, its pod selector, which now leaves out the
//! helpers their workload's own policy holds (and selects every pod it did where there is none).
//! `UPDATE_GOLDEN=1` writes the record.

use std::collections::BTreeMap;
use std::path::Path;

use ever_one_deploy_api::workload::Workload;
use serde_json::{Value, json};

use crate::policy;
use crate::routes::RouteApi;
use crate::standard::{Context, Owner, render};
use crate::tls::Tls;

const RECORD: &str = "fixtures/unlabelled.render.jsonl";

fn owner() -> Owner {
    Owner {
        workspace: "ws_1".into(),
        project: "prj_1".into(),
        environment: "env_1".into(),
        resource: "res_01JABCDEFGHJKMNPQRSTVWXYZ0".into(),
        instance: None,
    }
}

/// The deploy contract's own fixtures, and an app with a web process, a helper and a worker
/// (the shape of A-H68-6) before any of them had a reach.
pub(crate) fn workloads() -> Vec<(&'static str, Workload)> {
    let image = json!({ "registry": "ghcr.io", "repository": "acme/shop",
                        "digest": format!("sha256:{}", "b".repeat(64)) });
    let shop = json!({
        "processes": [
            { "name": "web", "image": image, "command": ["node"], "args": ["server.js"],
              "env": [{ "name": "MODE", "value": "prod" }],
              "ports": [{ "name": "http", "port": 3000 }],
              "probes": { "readiness": { "kind": "http", "port": "http", "path": "/health" } },
              "resources": { "cpu_millis": 500, "memory_mib": 512 },
              "replicas": 2 },
            { "name": "search", "image": image, "command": ["search-server"],
              "ports": [{ "name": "http", "port": 7700 }] },
            { "name": "worker", "image": image, "command": ["node", "worker.js"] },
        ],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    });
    vec![
        (
            "minimal",
            serde_json::from_str(include_str!(
                "../../contracts/deploy/fixtures/workloads/minimal.json"
            ))
            .unwrap(),
        ),
        (
            "full",
            serde_json::from_str(include_str!(
                "../../contracts/deploy/fixtures/workloads/full.json"
            ))
            .unwrap(),
        ),
        ("shop", serde_json::from_value(shop).unwrap()),
    ]
}

/// A context with today's defaults, and one of a cluster with a Gateway, an issuer, a node pool
/// and a pull secret.
fn contexts() -> Vec<(&'static str, Context)> {
    let plain = Context::new("ever-prj-1-env-1", owner());
    let mut cluster = Context::new("ever-prj-1-env-1", owner());
    cluster.route_api = RouteApi::Gateway {
        namespace: "gateway-system".into(),
        name: "ever".into(),
    };
    cluster.tls = Tls::ClusterIssuer("letsencrypt".into());
    cluster.node_selector = BTreeMap::from([("pool".to_owned(), "apps".to_owned())]);
    cluster.pull_secrets = vec!["regcred".into()];
    cluster.release = Some("rel_01".into());
    vec![("plain", plain), ("cluster", cluster)]
}

/// One line per workload and context, then the namespace's policy.
pub(crate) fn lines() -> String {
    let mut out = String::new();
    for (name, workload) in workloads() {
        for (context, cx) in contexts() {
            let rendered = match render(&workload, &cx) {
                Ok(set) => json!({
                    "objects": set.objects().iter().map(|o| o.body.clone()).collect::<Vec<Value>>()
                }),
                Err(refused) => json!({ "refused": refused }),
            };
            let line = json!({ "workload": name, "context": context, "render": rendered });
            out.push_str(&line.to_string());
            out.push('\n');
        }
    }
    let namespace = policy::network_policy(
        "ever-prj-1-env-1",
        &["ingress-nginx".to_owned()],
        &["10.20.0.0/16".to_owned()],
    );
    out.push_str(&json!({ "namespace_policy": namespace }).to_string());
    out.push('\n');
    out
}

#[test]
fn workloads_without_a_reach_render_the_recorded_bytes() {
    let fresh = lines();
    assert_eq!(fresh.lines().count(), 7);
    assert_eq!(lines(), fresh, "the same bytes twice in one run");
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(RECORD);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &fresh).expect("write the record");
        return;
    }
    let stored = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    // The one change by design: the namespace policy's pod selector.
    let stored = stored.lines().fold(String::new(), |mut out, line| {
        let mut value: Value = serde_json::from_str(line).unwrap();
        if let Some(policy) = value.get_mut("namespace_policy") {
            policy["spec"]["podSelector"] = json!({ "matchExpressions": [
                { "key": "one.ever.co/reach", "operator": "DoesNotExist" }
            ] });
        }
        out.push_str(&value.to_string());
        out.push('\n');
        out
    });
    assert!(
        stored == fresh,
        "{RECORD} is not what the render gives: run `UPDATE_GOLDEN=1 cargo test -p \
         ever-one-k8s-render unlabelled`, read the change and commit it"
    );
}
