//! What workloads that give no process a reach compile to on a node, recorded before spec 089 /
//! H68 decision 12 let a helper's reach be its app alone (`fixtures/unlabelled.compile.jsonl`):
//! such a workload's processes, jobs and network are exactly what they were. `UPDATE_GOLDEN=1`
//! writes the record.

use std::path::Path;

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::Subject;
use serde_json::json;

use crate::compile;

const RECORD: &str = "fixtures/unlabelled.compile.jsonl";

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
                "../../../contracts/deploy/fixtures/workloads/minimal.json"
            ))
            .unwrap(),
        ),
        (
            "full",
            serde_json::from_str(include_str!(
                "../../../contracts/deploy/fixtures/workloads/full.json"
            ))
            .unwrap(),
        ),
        ("shop", serde_json::from_value(shop).unwrap()),
    ]
}

pub(crate) fn subject() -> Subject {
    let workspace: WorkspaceId = "01JABCDEFGHJKMNPQRSTVWXYZ0".parse().unwrap();
    Subject::new(workspace, "prj_1", "env_prod", "res_shop")
}

/// One line per workload: its processes (or why it is refused), its jobs and its network.
pub(crate) fn lines() -> String {
    let subject = subject();
    let mut out = String::new();
    for (name, workload) in workloads() {
        let compiled = match compile::compile_for(&subject, &workload, Some("rel_01")) {
            Ok(processes) => json!({ "processes": processes }),
            Err(why) => json!({ "refused": why }),
        };
        let line = json!({
            "workload": name,
            "compiled": compiled,
            "jobs": compile::jobs(&subject, &workload, Some("rel_01")),
            "network": compile::network(&subject),
        });
        out.push_str(&line.to_string());
        out.push('\n');
    }
    out
}

#[test]
fn workloads_without_a_reach_compile_to_the_recorded_bytes() {
    let fresh = lines();
    assert_eq!(fresh.lines().count(), 3);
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
    assert!(
        stored == fresh,
        "{RECORD} is not what the compile gives: run `UPDATE_GOLDEN=1 cargo test -p \
         ever-one-plugin-target-node unlabelled`, read the change and commit it"
    );
}
