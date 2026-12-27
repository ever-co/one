//! The cluster render on a real `CloudNativePG` operator (spec 035 / H14 decision 11).
//!
//! Skipped with a message unless `KUBE_SANDBOX_ENV` names a kube-sandbox's `sandbox.env` whose
//! cluster runs the `cnpg` add-on (`tools/kube-sandbox/up.sh`). The test renders a database with
//! two logical databases, fills each rendered Secret's keys from its references as a cluster
//! target does (planted values here), applies the objects in a namespace of its own through the
//! sandbox node's `kubectl`, and checks what the operator made: the cluster healthy, the second
//! logical database, slot `a`'s login with its password over TCP, slot `b` refused, `pgvector` in
//! the `standard` image. The namespace is deleted at the end, pass or fail.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::too_many_lines,
    reason = "a sandbox test: a failed expect is the test failing, a skip says so, one scenario reads top to bottom"
)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::process::{Command, Stdio};

use ever_one_database_engine_api::{
    Credentials, DatabaseEngine, DbSpec, RolePasswords, testing::test_cx,
};
use ever_one_deploy_api::workload::SecretRef;
use ever_one_plugin_db_postgres::PostgresEngine;
use ever_one_plugin_db_postgres::cluster::SECRET_REFS;
use serde_json::{Value, json};

struct Sandbox {
    node: String,
    namespace: String,
}

impl Sandbox {
    fn kubectl(&self, args: &[&str], stdin: Option<&str>) -> (bool, String) {
        let mut cmd = Command::new("docker");
        cmd.args([
            "exec",
            "-i",
            &self.node,
            "kubectl",
            "--kubeconfig",
            "/etc/kubernetes/admin.conf",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("docker");
        if let Some(text) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        } else {
            drop(child.stdin.take());
        }
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.kubectl(
            &["delete", "namespace", &self.namespace, "--wait=false"],
            None,
        );
    }
}

fn sandbox() -> Option<Sandbox> {
    let Ok(path) = std::env::var("KUBE_SANDBOX_ENV") else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox (tools/kube-sandbox/up.sh)");
        return None;
    };
    let env: BTreeMap<String, String> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    Some(Sandbox {
        node: env["KUBE_SANDBOX_NODE"].clone(),
        namespace: format!("one-pgrender-{}", std::process::id()),
    })
}

/// End to end: the operator runs what the render gives it.
#[test]
fn the_operator_runs_the_rendered_database() {
    let Some(sb) = sandbox() else { return };
    let engine = PostgresEngine::new().unwrap();
    let spec: DbSpec = serde_json::from_value(json!({ "engine": "postgres", "storage_gib": 1,
        "memory_mib": 512, "databases": [{ "name": "shop" }, { "name": "logs" }] }))
    .unwrap();
    let mut cx = test_cx("main");
    let mut planted = BTreeMap::new();
    let mut credentials = Credentials::default();
    for role in spec.roles_in_force("main") {
        let database = role.database.clone().unwrap_or_default();
        let at = |slot: &str| SecretRef::named(format!("{database}_{}_{slot}", role.name));
        let passwords = RolePasswords {
            a: at("a"),
            b: at("b"),
        };
        planted.insert(
            passwords.a.name.clone(),
            format!("Planted{}{}x{}", database, role.name, std::process::id()),
        );
        credentials
            .roles
            .insert(Credentials::key(&database, &role.name), passwords);
    }
    cx.credentials = credentials;
    let mut objects = engine.render_kubernetes(&spec, &cx).unwrap().unwrap();
    // What a cluster target does with a rendered Secret: each key from its reference.
    for object in &mut objects {
        if object["kind"] != "Secret" {
            continue;
        }
        let refs: BTreeMap<String, SecretRef> = serde_json::from_str(
            object["metadata"]["annotations"][SECRET_REFS]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        for (key, reference) in refs {
            object["stringData"][key] = Value::String(planted[&reference.name].clone());
        }
    }
    let (ok, out) = sb.kubectl(&["create", "namespace", &sb.namespace], None);
    assert!(ok, "{out}");
    let mut manifest = String::new();
    for object in &objects {
        manifest.push_str("---\n");
        manifest.push_str(&serde_json::to_string(object).unwrap());
        manifest.push('\n');
    }
    // The operator's admission webhook can be slow on a busy machine: an apply it timed out is
    // tried again (apply is idempotent).
    let mut applied = (false, String::new());
    for _ in 0..8 {
        applied = sb.kubectl(&["apply", "-n", &sb.namespace, "-f", "-"], Some(&manifest));
        if applied.0 || !applied.1.contains("failed calling webhook") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(15));
    }
    assert!(applied.0, "apply: {}", applied.1);

    let mut phase = String::new();
    for _ in 0..80 {
        phase = sb
            .kubectl(
                &[
                    "-n",
                    &sb.namespace,
                    "get",
                    "cluster",
                    "main",
                    "-o",
                    "jsonpath={.status.phase}",
                ],
                None,
            )
            .1;
        if phase == "Cluster in healthy state" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    assert_eq!(phase, "Cluster in healthy state");

    let psql = |user: &str, password: &str, database: &str, sql: &str| {
        let pw = format!("PGPASSWORD={password}");
        sb.kubectl(
            &[
                "-n",
                &sb.namespace,
                "exec",
                "main-1",
                "-c",
                "postgres",
                "--",
                "env",
                &pw,
                "psql",
                "-X",
                "-At",
                "-h",
                "127.0.0.1",
                "-U",
                user,
                "-d",
                database,
                "-c",
                sql,
            ],
            None,
        )
    };
    let app = planted["shop_app_a"].clone();
    let (ok, out) = psql("shop_app_a", &app, "shop", "SELECT current_user");
    assert!(ok && out.contains("shop_app_a"), "slot a logs in: {out}");
    let (ok, _) = psql("shop_app_b", &app, "shop", "SELECT 1");
    assert!(!ok, "slot b waits for a rotation");
    let (ok, _) = psql(
        "shop_app_a",
        "wrong-password-0123456789",
        "shop",
        "SELECT 1",
    );
    assert!(!ok, "a wrong password connects nowhere (the control)");

    let mut databases = String::new();
    for _ in 0..24 {
        databases = sb
            .kubectl(
                &["-n", &sb.namespace, "exec", "main-1", "-c", "postgres", "--", "psql", "-X", "-At", "-c",
                  "SELECT string_agg(datname || ':' || pg_get_userbyid(datdba), ',' ORDER BY datname) FROM pg_database WHERE datname IN ('shop', 'logs')"],
                None,
            )
            .1;
        if databases.contains("logs:") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    assert_eq!(databases.trim(), "logs:logs_owner,shop:shop_owner_a");
    let (_, vector) = sb.kubectl(
        &[
            "-n",
            &sb.namespace,
            "exec",
            "main-1",
            "-c",
            "postgres",
            "--",
            "psql",
            "-X",
            "-At",
            "-c",
            "SELECT count(*) FROM pg_available_extensions WHERE name = 'vector'",
        ],
        None,
    );
    assert_eq!(vector.trim(), "1", "the standard image carries pgvector");
}
