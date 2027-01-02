//! A-H68-12: the check gives the same bytes on every machine for 50 pairs of document and report
//! (ten documents, five reports: three made from targets of One, two written as other platforms
//! report). The bytes are kept in `fixtures/a-h68-12.checks.jsonl`, one line a pair, written once
//! (`UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-app-document check::bytes`); every machine
//! that runs the test gives them again. An app with `postgres` on a report with only `sqlite` gives
//! `sql_engine_unavailable` and names the targets that fit, and the placement check only reads the
//! target directory.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use ever_one_app_document::{CapabilityReport, ComparisonOptions, compare_with_target};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_deploy_api::workload_target::{
    AgentLink, AgentRole, ListedTarget, SingleUseToken, TargetDirectory, TargetDraft, TargetKind,
    TargetRegistrar, TargetReport, TargetRow, VolumeSupport,
};
use ever_one_resources_api::model::PlacementSpec;
use ever_one_resources_api::slots::{PlacementCheck, PlacementCheckRequest};
use serde_json::{Value, json};

use super::{Placed, refusals, report_of};

const RECORD: &str = "fixtures/a-h68-12.checks.jsonl";

fn row(name: &str, kind: TargetKind, volumes: VolumeSupport) -> TargetRow {
    let mut row = TargetRow::new(format!("tgt_{name}"), kind, name);
    row.capabilities.volumes = volumes;
    row
}

/// The five reports, by the target's name: a node (every node keeps volumes), a cluster without
/// storage, a cluster in a region, a small machine with SQLite only and no helpers, an edge
/// platform.
fn reports() -> Vec<CapabilityReport> {
    let mut cluster = row("cluster", TargetKind::Kubernetes, VolumeSupport::Network);
    cluster.capabilities.regions = vec!["eu-west".into()];
    let written =
        |report: Value| -> CapabilityReport { serde_json::from_value(report).expect("a report") };
    vec![
        report_of(&row("disk", TargetKind::Node, VolumeSupport::Local)),
        report_of(&row("bare", TargetKind::Kubernetes, VolumeSupport::None)),
        report_of(&cluster),
        written(json!({
            "target": "small", "kind": "local", "forms": ["container"], "helpers": [],
            "needs": { "sql": { "available": true, "engines": ["sqlite"] } },
        })),
        written(json!({
            "target": "edge", "kind": "edge-cloud", "forms": ["worker", "static"], "helpers": [],
            "needs": {
                "sql": { "available": true, "engines": ["sqlite"] },
                "queue": { "available": true },
                "cache": { "available": false },
            },
        })),
    ]
}

/// A need `db` of SQL with these engines.
fn sql(engines: &[&str]) -> Value {
    json!({ "name": "db", "type": "sql", "engines": engines, "purpose": "The data." })
}

/// The ten documents, by name.
fn documents() -> Vec<(&'static str, Value)> {
    let web = || json!({ "name": "web", "role": "web", "port": 3000 });
    let worker = || json!({ "name": "worker", "role": "worker" });
    let search = || json!({ "name": "search", "role": "worker", "port": 7700 });
    let app = |mut spec: Value| {
        spec["appSpecVersion"] = json!(2);
        json!({ "kind": "app", "spec": spec })
    };
    let queue = json!({ "name": "mails", "type": "queue", "purpose": "Mails." });
    let cache = json!({ "name": "pages", "type": "cache", "purpose": "Pages.", "optional": true });
    let bundle = json!({ "form": "worker", "alternatives": [{ "form": "container" }] });
    vec![
        ("web", app(json!({ "components": [web()] }))),
        (
            "orders",
            app(json!({ "components": [web()], "needs": [sql(&["postgres"])] })),
        ),
        (
            "shop",
            app(json!({ "components": [web(), worker(), search()],
                "needs": [sql(&["postgres"])] })),
        ),
        (
            "notes",
            app(json!({ "components": [web()], "needs": [sql(&["sqlite"])] })),
        ),
        (
            "either",
            app(json!({ "components": [web()], "needs": [sql(&["postgres", "sqlite"])] })),
        ),
        (
            "mysql",
            app(json!({ "components": [web()], "needs": [sql(&["mysql"])] })),
        ),
        (
            "jobs",
            app(json!({ "components": [web(), worker()], "needs": [queue] })),
        ),
        (
            "cached",
            app(json!({ "components": [web()], "needs": [cache] })),
        ),
        (
            "bundle",
            app(json!({ "runtime": bundle, "components": [web()] })),
        ),
        (
            "excluded",
            app(json!({ "components": [web()], "targets": { "node": { "supported": false } } })),
        ),
    ]
}

/// Every report but the one at `at`, as the others of a comparison.
fn others(at: usize) -> Vec<CapabilityReport> {
    reports()
        .into_iter()
        .enumerate()
        .filter(|(i, _)| *i != at)
        .map(|(_, report)| report)
        .collect()
}

/// The comparison and the check's problems of every pair, one JSON line each.
fn lines() -> String {
    let mut out = String::new();
    for (name, document) in documents() {
        for (at, report) in reports().iter().enumerate() {
            let others = others(at);
            let options = ComparisonOptions {
                others: &others,
                ..ComparisonOptions::default()
            };
            let line = json!({
                "document": name,
                "report": report.target,
                "comparison": compare_with_target(&document, report, options),
                "problems": refusals(&document, report, &others),
            });
            out.push_str(&serde_json::to_string(&line).expect("JSON"));
            out.push('\n');
        }
    }
    out
}

#[test]
fn fifty_pairs_give_the_recorded_bytes() {
    let fresh = lines();
    assert_eq!(fresh.lines().count(), 50);
    assert_eq!(lines(), fresh, "the same bytes twice in one run");
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(RECORD);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &fresh).expect("write the record");
        return;
    }
    let stored = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    assert!(
        stored == fresh,
        "{RECORD} is not what the check gives: run `UPDATE_GOLDEN=1 cargo test -p \
         ever-one-plugin-app-document check::bytes`, read the change and commit it"
    );
}

#[test]
fn postgres_on_a_report_with_only_sqlite_names_the_targets_that_fit() {
    let documents = documents();
    let reports = reports();
    let (orders, small) = (&documents[1].1, &reports[3]);
    let refused = refusals(orders, small, &others(3));
    assert!(
        refused.iter().any(|problem| {
            problem.message.starts_with("sql_engine_unavailable: ")
                && problem
                    .message
                    .ends_with(" Targets that fit: disk, cluster.")
        }),
        "{refused:?}"
    );
}

/// A target directory that answers reads from its rows and counts every call that would write.
struct Directory {
    rows: Vec<TargetRow>,
    writes: AtomicUsize,
}

impl Directory {
    fn wrote<T>(&self) -> Result<T, OneError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Err(OneError::invalid("a check does not write"))
    }
}

#[async_trait]
impl TargetRegistrar for Directory {
    async fn create(&self, _draft: TargetDraft) -> Result<String, OneError> {
        self.wrote()
    }

    async fn remove(&self, _target: &str) -> Result<(), OneError> {
        self.wrote()
    }

    async fn issue_agent_enrollment(
        &self,
        _target: &str,
        _role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        self.wrote()
    }

    async fn link(&self, _target: &str) -> Result<Option<AgentLink>, OneError> {
        Ok(None)
    }

    async fn report(&self, _target: &str, _report: TargetReport) -> Result<(), OneError> {
        self.wrote()
    }

    async fn resolve(&self, target: &str) -> Result<Option<TargetRow>, OneError> {
        Ok(self.rows.iter().find(|row| row.id == target).cloned())
    }

    async fn list(
        &self,
        _workspace: WorkspaceId,
        _kind: Option<TargetKind>,
    ) -> Result<Vec<ListedTarget>, OneError> {
        let listed = |row: &TargetRow| ListedTarget {
            row: row.clone(),
            linked: false,
        };
        Ok(self.rows.iter().map(listed).collect())
    }
}

/// Runs a future the fake directory makes ready at once.
fn now<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the fake directory answers at once"),
    }
}

#[test]
fn the_placement_check_only_reads_the_target_directory() {
    let directory = Arc::new(Directory {
        rows: vec![
            row("disk", TargetKind::Node, VolumeSupport::Local),
            row("bare", TargetKind::Kubernetes, VolumeSupport::None),
        ],
        writes: AtomicUsize::new(0),
    });
    let targets = TargetDirectory::new();
    targets.install(directory.clone()).expect("installed");
    let placed = Placed { targets };
    let spec = json!({
        "processes": [{ "name": "web" }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
        "document": {
            "path": ".works/works.yml", "hash": "0".repeat(64), "form": "container",
            "needs": [{ "name": "notes", "type": "sql", "engines": ["sqlite"],
                "purpose": "Notes." }],
        },
    });
    let check = |target: &str| {
        let placement = PlacementSpec {
            target: target.into(),
            pool: None,
            constraints: Value::Null,
        };
        now(placed.check(PlacementCheckRequest {
            workspace: WorkspaceId::new(),
            principal: &Principal::System,
            kind: "app",
            spec: &spec,
            placement: &placement,
            placed: false,
        }))
        .expect("checked")
    };
    let refused = check("tgt_bare");
    assert!(
        refused
            .iter()
            .any(|p| p.message.ends_with(" Targets that fit: disk.")),
        "{refused:?}"
    );
    assert_eq!(check("tgt_disk"), Vec::new());
    assert_eq!(directory.writes.load(Ordering::SeqCst), 0);
}
