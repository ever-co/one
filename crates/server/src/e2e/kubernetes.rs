//! Kubernetes targets end to end (spec 028 / H07) on the assembled app and real Postgres, against a
//! stand-in API server served over TLS with its own CA: a cluster is attached with a kubeconfig,
//! the attach program validates, discovers and activates it, the compute registry reports it, and
//! its credential is never seen again on any surface.

use axum::http::{Method, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_k8s_apply::testing::{FakeApiServer, Recorded};
use ever_one_plugin_kubernetes::rbac::RULES;
use serde_json::{Value, json};

use super::{App, Client, app_with, unique};

mod fleet;
#[cfg(all(
    unix,
    feature = "plugin-builds",
    feature = "plugin-builder-fake",
    feature = "plugin-registry-fake",
    feature = "plugin-vcs-fake",
))]
pub(super) mod install;
mod observer;
mod operator;
mod preview;

/// The token the stand-in's credential carries: it must appear nowhere but sealed.
pub(super) const PLANTED: &str = "planted-sa-token-7f3c9e1d2b";

pub(super) fn kubeconfig(server: &str, ca_pem: &str, token: &str) -> String {
    format!(
        "apiVersion: v1\nkind: Config\ncurrent-context: lab\n\
         contexts:\n- name: lab\n  context:\n    cluster: lab\n    user: one\n\
         clusters:\n- name: lab\n  cluster:\n    server: {server}\n    certificate-authority-data: {}\n\
         users:\n- name: one\n  user:\n    token: {token}\n",
        STANDARD.encode(ca_pem)
    )
}

/// The published RBAC as a rules review lists it, minus `drop` (`(verb, resource)` pairs).
pub(super) fn published(drop: &[(&str, &str)]) -> Vec<Value> {
    let mut out = Vec::new();
    for rule in RULES {
        for resource in rule.resources {
            let verbs: Vec<&str> = rule
                .verbs
                .iter()
                .copied()
                .filter(|v| !drop.contains(&(*v, *resource)))
                .collect();
            if !verbs.is_empty() {
                let mut r =
                    json!({ "verbs": verbs, "apiGroups": [rule.group], "resources": [resource] });
                if !rule.names.is_empty() {
                    r["resourceNames"] = json!(rule.names);
                }
                out.push(r);
            }
        }
    }
    out
}

/// A small cluster: Kubernetes 1.36, two ready workers, Gateway API and metrics, a default
/// storage class; its credential holds `rules`.
pub(super) fn cluster(
    rules: Vec<Value>,
) -> impl Fn(&Recorded) -> Option<(StatusCode, Value)> + Send + Sync + 'static {
    move |call: &Recorded| {
        let list = |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
        let worker = |name: &str| {
            json!({
                "metadata": { "name": name, "uid": format!("uid-{name}") },
                "status": { "conditions": [{ "type": "Ready", "status": "True" }],
                            "nodeInfo": { "architecture": "arm64" },
                            "allocatable": { "cpu": "2", "memory": "4Gi" } }
            })
        };
        match call.path.as_str() {
            "/version" => Some((
                StatusCode::OK,
                json!({ "gitVersion": "v1.36.4", "minor": "36" }),
            )),
            "/apis" => Some((
                StatusCode::OK,
                json!({ "groups": [{ "name": "apps" }, { "name": "autoscaling" },
                                   { "name": "metrics.k8s.io" }, { "name": "gateway.networking.k8s.io" }] }),
            )),
            "/api/v1/nodes" => list(json!([worker("w1"), worker("w2")])),
            "/apis/storage.k8s.io/v1/storageclasses" => list(json!([{
                "metadata": { "name": "standard",
                              "annotations": { "storageclass.kubernetes.io/is-default-class": "true" } },
                "provisioner": "csi.example"
            }])),
            "/apis/gateway.networking.k8s.io/v1/gatewayclasses" => {
                list(json!([{ "metadata": { "name": "edge" } }]))
            }
            "/apis/authorization.k8s.io/v1/selfsubjectrulesreviews" => Some((
                StatusCode::CREATED,
                json!({ "status": { "resourceRules": rules, "incomplete": false } }),
            )),
            "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews" => Some((
                StatusCode::CREATED,
                json!({ "status": { "allowed": false } }),
            )),
            _ => list(json!([])),
        }
    }
}

/// A team for `client` on the Enterprise plan (bringing a cluster is an Enterprise feature).
pub(super) async fn enterprise_team(app: &App, client: &mut Client) -> String {
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": "Clusters" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let id = team["id"].as_str().unwrap().to_owned();
    // The control first: on its free plan the team may not attach.
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": "early", "kubeconfig": "kind: Config" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("Enterprise"),
        "{body}"
    );
    sqlx::query(
        "INSERT INTO p_billing.accounts (workspace_id, plan, status, period_start, period_end)
         VALUES ($1, 'enterprise', 'active', now(), now() + interval '30 days')
         ON CONFLICT (workspace_id) DO UPDATE SET plan = 'enterprise', status = 'active'",
    )
    .bind(&id)
    .execute(app.inspect())
    .await
    .unwrap();
    id
}

async fn attach_app() -> Option<App> {
    // The stand-in listens on loopback: this installation may reach private API servers.
    app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true } }),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_is_attached_validated_discovered_and_reported() {
    let Some(app) = attach_app().await else {
        return;
    };
    let fake = FakeApiServer::new();
    fake.answer_with(cluster(published(&[])));
    let (server, ca) = fake.serve_tls().await;
    let mut alice = app.sign_in(&unique("kube")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let name = format!(
        "lab-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );

    // A-H07-5 through the API: a dangerous shape is refused with its reason, before anything
    // is stored.
    let exec = kubeconfig(&server, &ca, PLANTED).replace(
        &format!("    token: {PLANTED}\n"),
        "    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      command: get-token\n",
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": name, "kubeconfig": exec })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "refused-kubeconfig", "{body}");

    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": name, "kubeconfig": kubeconfig(&server, &ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    assert_eq!(attached["state"], "attaching");
    let target = attached["id"].as_str().unwrap().to_owned();
    assert!(target.starts_with("tgt_"));
    let program = attached["program"].as_str().unwrap().to_owned();
    app.drive_program(&program).await;

    let (status, view) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/clusters/{target}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], "active", "{view}");
    assert_eq!(view["version"], "1.36.4");
    assert_eq!(view["nodes_ready"], 2);
    assert_eq!(view["validation"]["missing"], json!([]));
    assert_eq!(view["validation"]["version_supported"], true);
    assert_eq!(view["custom_ca"], true);
    assert!(view.get("credential_sealed").is_none() && view.get("ca_pem").is_none());

    // The compute registry holds the cluster as a healthy `kubernetes` target with what
    // discovery found.
    let (status, targets) = alice
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{targets}");
    let row = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == target.as_str())
        .unwrap_or_else(|| panic!("{targets}"))
        .clone();
    assert_eq!(row["kind"], "kubernetes");
    assert_eq!(row["health"], "healthy");
    // A gateway class alone publishes nothing: no Gateway is named yet, and no ingress class.
    assert_eq!(row["capabilities"]["route_api"], "none");
    assert_eq!(row["capabilities"]["arch"], json!(["arm64"]));
    assert_eq!(row["capabilities"]["kubernetes_version"], "1.36.4");
    assert_eq!(row["capacity"]["nodes"], 2);
    // Naming the Gateway routes attach to, then the next discovery pass: Gateway API.
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/kubernetes/clusters/{target}"),
            Some(json!({ "gateway_ref": "edge/public", "ingress_namespaces": ["edge"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["gateway_ref"], "edge/public");
    assert_eq!(updated["ingress_namespaces"], json!(["edge"]));
    // Where workloads run and what they may reach (decisions 12, 24), checked before they are kept.
    let placement = json!({
        "egress_allow": ["10.20.0.0/16", "fd00:1::/64"],
        "node_selector": { "pool": "tenants" },
        "tolerations": [{ "key": "dedicated", "operator": "Equal", "value": "tenants", "effect": "NoSchedule" }],
    });
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/kubernetes/clusters/{target}"),
            Some(placement.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    for key in ["egress_allow", "node_selector", "tolerations"] {
        assert_eq!(updated[key], placement[key], "{key}");
    }
    for bad in [
        json!({ "egress_allow": ["10.20.0.0/33"] }),
        json!({ "node_selector": { "pool": "a b" } }),
        json!({ "tolerations": [{ "operator": "Sometimes" }] }),
    ] {
        let (status, refused) = alice
            .call(
                Method::PATCH,
                &format!("/v1/kubernetes/clusters/{target}"),
                Some(bad.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {refused}");
    }
    let (status, refused) = alice
        .call(
            Method::PATCH,
            &format!("/v1/kubernetes/clusters/{target}"),
            Some(json!({ "gateway_ref": "not a gateway" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    super::run_job(&app, "kubernetes.discover").await;
    let (_, targets) = alice
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    let row = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == target.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["capabilities"]["route_api"], "gateway", "{row}");

    // Every request carried the planted token as its bearer, to the pinned address.
    let calls = fake.take();
    assert!(!calls.is_empty());
    assert!(
        calls
            .iter()
            .all(|c| c.authorization.as_deref() == Some(&format!("Bearer {PLANTED}"))),
        "every call signs in with the stored credential"
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.path.ends_with("/pods") || c.path.ends_with("/secrets"))
    );

    // A-H07-6: the credential is nowhere but sealed (responses above, the list, the database's
    // events, audit rows, program state, the registry's config).
    let (_, list) = alice
        .call(Method::GET, "/v1/kubernetes/clusters", None)
        .await;
    for text in [
        attached.to_string(),
        view.to_string(),
        list.to_string(),
        targets.to_string(),
    ] {
        assert!(!text.contains(PLANTED), "a response holds the credential");
    }
    let pool = app.inspect();
    let sealed: String = sqlx::query_scalar(
        "SELECT credential_sealed FROM p_kubernetes.clusters WHERE target_id = $1",
    )
    .bind(&target)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!sealed.contains(PLANTED), "the credential is stored sealed");
    for (table, query) in [
        (
            "events",
            "SELECT count(*) FROM one_outbox WHERE data::text LIKE $1",
        ),
        (
            "audit",
            "SELECT count(*) FROM one_audit WHERE data::text LIKE $1",
        ),
        (
            "programs",
            "SELECT count(*) FROM one_program WHERE state::text LIKE $1 OR coalesce(outcome::text, '') LIKE $1",
        ),
        (
            "targets",
            "SELECT count(*) FROM p_compute.targets WHERE config::text LIKE $1",
        ),
    ] {
        let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .bind(format!("%{PLANTED}%"))
            .fetch_one(pool)
            .await
            .unwrap_or_else(|e| panic!("{table}: {e}"));
        assert_eq!(found, 0, "the credential reached the {table}");
    }
    // The control of that check: the cluster's own events do carry its name.
    let named: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE topic = $1 AND data->>'name' = $2",
    )
    .bind(format!("kubernetes:{team}"))
    .bind(&name)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(named >= 2, "attach and activation are on the topic");

    // A-H07-7 through the API: the credential loses `pods/exec` and `patch networkpolicies`,
    // and validation names exactly those.
    fake.answer_with(cluster(published(&[
        ("create", "pods/exec"),
        ("get", "pods/exec"),
        ("patch", "networkpolicies"),
    ])));
    let (status, report) = alice
        .call(
            Method::POST,
            &format!("/v1/kubernetes/clusters/{target}/validate"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["passes"], false);
    let missing: Vec<&str> = report["missing"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["permission"].as_str())
        .collect();
    assert_eq!(
        missing,
        [
            "create pods/exec",
            "get pods/exec",
            "patch networkpolicies.networking.k8s.io"
        ]
    );

    // The RBAC to apply, for the cluster's scope.
    let (status, rbac) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/clusters/{target}/rbac"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rbac}");
    assert_eq!(rbac["scope"], "cluster");
    assert!(
        rbac["yaml"]
            .as_str()
            .unwrap()
            .contains("name: ever-one-workloads")
    );

    // A second attach of the same name is refused, and leaves the first untouched.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": name, "kubeconfig": kubeconfig(&server, &ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "name-taken");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attach_with_missing_access_waits_for_a_person_and_goes_on_when_fixed() {
    let Some(app) = attach_app().await else {
        return;
    };
    let fake = FakeApiServer::new();
    fake.answer_with(cluster(published(&[("list", "nodes")])));
    let (server, ca) = fake.serve_tls().await;
    let mut alice = app.sign_in(&unique("kube")).await;
    enterprise_team(&app, &mut alice).await;
    let name = format!(
        "wait-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": name, "kubeconfig": kubeconfig(&server, &ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    let target = attached["id"].as_str().unwrap().to_owned();
    let program = attached["program"].as_str().unwrap().to_owned();
    app.drive_program(&program).await;
    let (_, waiting) = alice
        .call(Method::GET, &format!("/v1/programs/{program}"), None)
        .await;
    assert_eq!(waiting["status"], "waiting", "{waiting}");
    let (_, view) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/clusters/{target}"),
            None,
        )
        .await;
    assert_eq!(view["state"], "attaching");
    assert_eq!(view["validation"]["missing"][0]["permission"], "list nodes");

    // The person grants the verb; validating again wakes the attach, which finishes.
    fake.answer_with(cluster(published(&[])));
    let (status, report) = alice
        .call(
            Method::POST,
            &format!("/v1/kubernetes/clusters/{target}/validate"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["passes"], true);
    app.drive_program(&program).await;
    let (_, view) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/clusters/{target}"),
            None,
        )
        .await;
    assert_eq!(view["state"], "active", "{view}");
}

/// The kube-sandbox's facts (`tools/kube-sandbox/up.sh`), when `KUBE_SANDBOX_ENV` names them.
fn sandbox() -> Option<std::collections::BTreeMap<String, String>> {
    let path = std::env::var("KUBE_SANDBOX_ENV").ok()?;
    let text = std::fs::read_to_string(path).ok()?;
    Some(
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.trim_matches('"').to_owned()))
            .collect(),
    )
}

/// A-H07-1 through the platform, on a real cluster: the kube-sandbox is attached with a
/// kubeconfig, a resource placed on it is rolled out by `deployments.rollout`, and the cluster
/// runs it (its Deployment carries the resource's labels and the release's image). Skipped
/// without `KUBE_SANDBOX_ENV`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_rolls_out_onto_an_attached_cluster() {
    let Some(env) = sandbox() else {
        eprintln!("KUBE_SANDBOX_ENV not set; skipping (tools/kube-sandbox/up.sh)");
        return;
    };
    let Some(app) = attach_app().await else {
        return;
    };
    let mut alice = app.sign_in(&unique("kube")).await;
    enterprise_team(&app, &mut alice).await;
    let ca = std::fs::read_to_string(&env["KUBE_SANDBOX_CA_FILE"]).unwrap();
    let token = std::fs::read_to_string(&env["KUBE_SANDBOX_TOKEN_FILE"]).unwrap();
    let name = format!(
        "kind-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": name,
                         "kubeconfig": kubeconfig(&env["KUBE_SANDBOX_API_SERVER"], &ca, token.trim()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    let cluster = attached["id"].as_str().unwrap().to_owned();
    app.drive_program(attached["program"].as_str().unwrap())
        .await;
    let (_, view) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/clusters/{cluster}"),
            None,
        )
        .await;
    assert_eq!(view["state"], "active", "{view}");
    assert_eq!(
        view["validation"]["broader_than_needed"], true,
        "the sandbox's account is cluster-admin"
    );

    // The registry now serves the target through the adapter: its verbs are claimed.
    let (_, targets) = alice
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    let row = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == cluster.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["capabilities"]["exec"], true, "{row}");
    assert_eq!(row["capabilities"]["logs"], true, "{row}");

    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("kube-{}", &ulid::Ulid::new().to_string().to_lowercase()[20..]), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let image = format!(
        "{}/{}@{}",
        env["KUBE_SANDBOX_REGISTRY"],
        env["KUBE_SANDBOX_IMAGE_REPOSITORY"],
        env["KUBE_SANDBOX_IMAGE_V1"]
    );
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": image }, "placement": { "target": cluster },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap().to_owned();
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": id })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let deployment = started["deployment"]["id"].as_str().unwrap().to_owned();
    let program = started["program"].as_str().unwrap().to_owned();
    let mut row = Value::Null;
    for _ in 0..super::looks(1000) {
        app.drive_program(&program).await;
        let (_, now) = alice
            .call(Method::GET, &format!("/v1/deployments/{deployment}"), None)
            .await;
        row = now;
        if matches!(row["status"].as_str(), Some("ready" | "error" | "canceled")) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert_eq!(row["status"], "ready", "{row}");

    // What runs on the cluster, as its own API says.
    let api = env["KUBE_SANDBOX_API_SERVER"].clone();
    let roots = ever_one_k8s_apply::connect::cluster_ca(ca.as_bytes(), "the sandbox CA").unwrap();
    let mut builder = reqwest::Client::builder().tls_built_in_root_certs(false);
    for root in roots {
        builder = builder.add_root_certificate(root);
    }
    let admin = ever_one_k8s_apply::Client::new(builder.build().unwrap(), api, token.trim());
    let listed = admin
        .list(
            "/apis/apps/v1/deployments",
            &format!("labelSelector=one.ever.co/resource={id}"),
            10,
        )
        .await
        .unwrap();
    assert_eq!(
        listed.items.len(),
        1,
        "one Deployment for the resource's one process"
    );
    let d = &listed.items[0];
    assert_eq!(
        d["spec"]["template"]["spec"]["containers"][0]["image"],
        image.as_str()
    );
    assert_eq!(d["status"]["readyReplicas"], 1, "{d}");
    let namespace = d["metadata"]["namespace"].as_str().unwrap().to_owned();

    // A-H07-18, the `remove` half: once the export offer is answered, the detach destroys what
    // runs there, then forgets the cluster.
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/kubernetes/clusters/{cluster}/detach"),
            Some(json!({ "mode": "remove", "export": "declined" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    app.drive_program(started["program"].as_str().unwrap())
        .await;
    let left = admin
        .list(
            "/apis/apps/v1/deployments",
            &format!("labelSelector=one.ever.co/resource={id}"),
            10,
        )
        .await
        .unwrap();
    assert!(
        left.items.is_empty(),
        "the resource was destroyed: {:?}",
        left.items
    );
    let (status, _) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/clusters/{cluster}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the cluster is forgotten");

    // Clean the sandbox: the resource's namespace goes.
    admin
        .delete(&format!("/api/v1/namespaces/{namespace}"))
        .await
        .unwrap();
}

/// A-H07-18, the `leave` half, through the API: `remove` without the export answer starts
/// nothing; a detach that leaves the workloads writes nothing to the cluster (the stand-in API
/// server records no write), and the cluster is forgotten: its row is gone from the lists and the
/// registry, and its name is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_cluster_is_forgotten_and_its_workloads_left_running() {
    let Some(app) = attach_app().await else {
        return;
    };
    let fake = FakeApiServer::new();
    fake.answer_with(cluster(published(&[])));
    let (server, ca) = fake.serve_tls().await;
    let mut alice = app.sign_in(&unique("kube")).await;
    enterprise_team(&app, &mut alice).await;
    let name = format!(
        "gone-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": name, "kubeconfig": kubeconfig(&server, &ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    let target = attached["id"].as_str().unwrap().to_owned();
    app.drive_program(attached["program"].as_str().unwrap())
        .await;

    let (status, refused) = alice
        .call(
            Method::POST,
            &format!("/v1/kubernetes/clusters/{target}/detach"),
            Some(json!({ "mode": "remove" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("export"),
        "the refusal makes the export offer: {refused}"
    );

    let _ = fake.take();
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/kubernetes/clusters/{target}/detach"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["mode"], "leave");
    app.drive_program(started["program"].as_str().unwrap())
        .await;
    let writes: Vec<String> = fake
        .take()
        .into_iter()
        .filter(|c| c.method != "GET")
        .map(|c| format!("{} {}", c.method, c.path))
        .collect();
    assert!(
        writes.is_empty(),
        "leave writes nothing to the cluster: {writes:?}"
    );

    let (status, _) = alice
        .call(
            Method::GET,
            &format!("/v1/kubernetes/clusters/{target}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, targets) = alice
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    assert!(
        !targets
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == target.as_str()),
        "the registry forgot it: {targets}"
    );
    // The name is free again.
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": name, "kubeconfig": kubeconfig(&server, &ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
}

/// Spec 028 / H07 decision 27 through the API: a `GitOps` target names a repository the workspace's
/// connection reads (on the fake host) and a branch it has; it joins the registry as a `gitops`
/// target. A repository the connection cannot read, a branch it does not have and a second target
/// of the same name are refused; removing it writes nothing to the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gitops_target_names_a_repository_its_connection_reads() {
    let Some(app) = attach_app().await else {
        return;
    };
    let mut alice = app.sign_in(&unique("kube")).await;
    enterprise_team(&app, &mut alice).await;
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let connection = con["id"].as_str().unwrap().to_owned();
    let repo = format!(
        "gitops-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    fake.fake()
        .create_with("fake-org", &repo, &[("README.md", "# fleet\n")])
        .expect("a fresh repository");
    let before = fake.fake().commit_count(&ever_one_vcs_api::RepoRef {
        host: "fake".into(),
        owner: "fake-org".into(),
        repo: repo.clone(),
    });
    let attach = |body: Value| {
        let mut body = body;
        body["connection"] = json!(connection);
        body["host"] = json!("fake");
        body
    };
    for (body, reason) in [
        (
            json!({ "name": "fleet", "repository": "fake-org/no-such-repo" }),
            "no-repository",
        ),
        (
            json!({ "name": "fleet", "repository": format!("fake-org/{repo}"), "branch": "nope" }),
            "no-branch",
        ),
    ] {
        let (status, refused) = alice
            .call(Method::POST, "/v1/kubernetes/gitops", Some(attach(body)))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert!(refused.to_string().contains(reason), "{refused}");
    }
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(attach(
                json!({ "name": "fleet", "repository": format!("fake-org/{repo}"),
                                "path": "apps", "controller": "argocd" }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    assert_eq!(target["layout"], "flat");
    assert_eq!(target["branch"], "main");
    let id = target["id"].as_str().unwrap().to_owned();
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(attach(
                json!({ "name": "fleet", "repository": format!("fake-org/{repo}") }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");

    let (_, targets) = alice
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    let row = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .cloned()
        .expect("the registry lists the GitOps target");
    assert_eq!(row["kind"], "gitops", "{row}");
    assert_eq!(row["health"], "healthy", "the attached branch was read");
    observer::check_branch_health(&app, &mut alice, &id).await;
    let (_, listed) = alice.call(Method::GET, "/v1/kubernetes/gitops", None).await;
    assert_eq!(listed["targets"][0]["id"], id.as_str(), "{listed}");

    let (status, removed) = alice
        .call(Method::DELETE, &format!("/v1/kubernetes/gitops/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/kubernetes/gitops/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let after = fake.fake().commit_count(&ever_one_vcs_api::RepoRef {
        host: "fake".into(),
        owner: "fake-org".into(),
        repo,
    });
    assert_eq!(before, after, "nothing was written to the repository");
}

/// A-H07-4 on the fake host, through the `gitops` adapter: a release is one commit of exactly the
/// rendered files on its own branch and one change request; the same key again changes nothing;
/// a second release waits while the first is open; once merged the target says `unknown` with
/// `delivered` (no observer); the same release again opens nothing; a file someone else put in
/// the folder survives the next release; a secret reference is refused before anything is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: propose, replay, queue, merge, no-change, a foreign file, a secret"
)]
async fn a_release_on_a_gitops_target_is_one_commit_and_one_change_request() {
    use ever_one_deploy_api::workload::Workload;
    use ever_one_deploy_api::workload_target::{
        IdempotencyKey, ProcessState, Subject, TargetCx, TargetError, TargetKind, TargetRow,
        WorkloadTargets,
    };
    let Some(app) = attach_app().await else {
        return;
    };
    let mut alice = app.sign_in(&unique("kube")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let ws: ever_one_core::WorkspaceId = team.parse().unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let name = format!("gitops-{tag}");
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = fake
        .fake()
        .create_with("fake-org", &name, &[("README.md", "# fleet\n")])
        .expect("a fresh repository");
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(
                json!({ "name": "fleet", "connection": con["id"], "host": "fake",
                         "repository": format!("fake-org/{name}"), "path": "apps" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let row = TargetRow::new(target["id"].as_str().unwrap(), TargetKind::Gitops, "fleet");
    let adapter = app
        .assembled
        .composition
        .host
        .resources()
        .get::<WorkloadTargets>()
        .and_then(|t| t.get(TargetKind::Gitops))
        .expect("the gitops adapter is registered");
    let subject = Subject::new(
        ws,
        format!("prj_{tag}"),
        format!("env_{tag}"),
        format!("res_{tag}"),
    );
    let workload = |replicas: u32, env: Value| -> Workload {
        serde_json::from_value(json!({ "processes": [{
            "name": "web", "replicas": replicas, "env": env,
            "image": { "registry": "registry.test", "repository": "web",
                       "digest": format!("sha256:{}", "a".repeat(64)) },
            "ports": [{ "name": "http", "port": 8080 }] }] }))
        .unwrap()
    };
    let cx = TargetCx::new();
    let propose = |w: Workload, key: &'static str| {
        let (adapter, row, subject) = (adapter.clone(), row.clone(), subject.clone());
        async move {
            let observed = adapter.observe(&TargetCx::new(), &row, &subject).await?;
            let plan = adapter.plan(&TargetCx::new(), &row, &w, &observed).await?;
            adapter
                .apply(&TargetCx::new(), &row, &plan, IdempotencyKey::derived(key))
                .await
        }
    };

    // A secret reference is refused at plan: nothing reaches the repository.
    let secret = propose(
        workload(
            1,
            json!([{ "name": "KEY", "secret_ref": { "name": "api" } }]),
        ),
        "g:secret",
    )
    .await;
    assert!(matches!(secret, Err(TargetError::Invalid(_))), "{secret:?}");
    assert!(fake.fake().change_requests(&repo).is_empty());

    let first = propose(workload(1, json!([])), "g:1").await.unwrap();
    assert!(!first.replayed && !first.changed.is_empty(), "{first:?}");
    let requests = fake.fake().change_requests(&repo);
    assert_eq!(requests.len(), 1, "one change request");
    let branch = requests[0].head_ref.clone();
    assert!(branch.starts_with("ever-one/"), "{branch}");
    let on_branch = fake.fake().files_at(&repo, &branch);
    let main = fake.fake().files_at(&repo, "main");
    assert_eq!(main.len(), 1, "main is untouched until the merge");
    let written: Vec<&String> = on_branch
        .keys()
        .filter(|p| p.starts_with("apps/"))
        .collect();
    let folder = written[0].rsplit_once('/').unwrap().0.to_owned();
    let names: Vec<&str> = written
        .iter()
        .map(|p| p.rsplit_once('/').unwrap().1)
        .collect();
    assert!(names.contains(&"kustomization.yaml"), "{names:?}");
    assert!(
        names.iter().any(|n| n.starts_with("deployment-")),
        "{names:?}"
    );
    assert!(
        names.iter().any(|n| n.starts_with("namespace-")),
        "{names:?}"
    );
    assert!(
        on_branch[&format!("{folder}/kustomization.yaml")].starts_with("# Rendered by Ever One"),
        "the kustomization carries the marker"
    );

    // The same key again: nothing new.
    assert!(
        propose(workload(1, json!([])), "g:1")
            .await
            .unwrap()
            .replayed
    );
    // Another release while the first is open waits.
    let queued = propose(workload(3, json!([])), "g:2").await;
    assert!(
        matches!(&queued, Err(TargetError::Transient(m)) if m.contains("proposal-open")),
        "{queued:?}"
    );
    let open = adapter.observe(&cx, &row, &subject).await.unwrap();
    assert_eq!(open.processes[0].state, ProcessState::Pending);

    fake.fake()
        .merge_change_request(&repo, requests[0].number)
        .unwrap();
    let merged = adapter.observe(&cx, &row, &subject).await.unwrap();
    assert_eq!(
        merged.processes[0].state,
        ProcessState::Unknown,
        "never running on faith"
    );
    assert!(
        merged.processes[0]
            .conditions
            .iter()
            .any(|c| c.kind == "delivered")
    );

    // The same release again: no change, no change request.
    propose(workload(1, json!([])), "g:3").await.unwrap();
    assert_eq!(
        fake.fake().change_requests(&repo).len(),
        1,
        "no-change opens nothing"
    );

    // Someone adds a file to the folder; the next release keeps it.
    let foreign = format!("{folder}/notes.md");
    let mut changes = std::collections::BTreeMap::new();
    changes.insert(foreign.clone(), Some("by hand\n".to_owned()));
    fake.fake()
        .commit_to(&repo, "main", &changes, "a note")
        .unwrap();
    propose(workload(3, json!([])), "g:2").await.unwrap();
    let requests = fake.fake().change_requests(&repo);
    assert_eq!(requests.len(), 2);
    assert_ne!(
        requests[0].head_ref, requests[1].head_ref,
        "a release has a branch of its own"
    );
    assert!(
        requests.iter().all(|r| !r.head_ref.contains(':')),
        "a branch name a Git host accepts: {requests:?}"
    );
    let second = fake.fake().files_at(&repo, &requests[1].head_ref);
    assert_eq!(
        second.get(&foreign).map(String::as_str),
        Some("by hand\n"),
        "a foreign file survives: main {:?}; second branch {:?}; requests {:?}",
        fake.fake()
            .files_at(&repo, "main")
            .keys()
            .collect::<Vec<_>>(),
        second.keys().collect::<Vec<_>>(),
        requests
            .iter()
            .map(|r| (r.number, r.head_ref.clone(), r.state.clone()))
            .collect::<Vec<_>>()
    );
    assert!(
        !second[&format!("{folder}/kustomization.yaml")].contains("notes.md"),
        "and is never listed"
    );
}

/// Makes `program` due now: a rollout looks at an open change request once a minute, and a test
/// does not wait for it.
async fn due(pool: &ever_one_db::PgPool, program: &str) {
    sqlx::query("UPDATE one_program SET next_run_at = now(), wait_until = NULL WHERE id = $1")
        .bind(program)
        .execute(pool)
        .await
        .unwrap();
}
/// The deployment row `dpl`.
async fn row(client: &mut Client, dpl: &str) -> Value {
    let (status, row) = client
        .call(Method::GET, &format!("/v1/deployments/{dpl}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    row
}
/// Starts a rollout of `resource`: its deployment and program.
async fn start(client: &mut Client, resource: &str) -> (String, String) {
    let (status, started) = client
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": resource })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    (
        started["deployment"]["id"].as_str().unwrap().to_owned(),
        started["program"].as_str().unwrap().to_owned(),
    )
}

/// A-H07-20 through `deployments.rollout` and the `gitops` adapter on the fake host (spec 028
/// decisions 28 and 29): the rollout waits while its change request is open and ends delivered
/// (`unknown`, never `ready`) once it is merged; a rollout canceled while its change request is
/// open closes it with the reason and changes nothing on the target branch; the next release's
/// change request names the one it follows. Promote into such an environment is refused by
/// `manual::promote` (spec 028 decision 30a), tested there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: propose, merge, deliver, cancel, supersede"
)]
async fn a_rollout_onto_a_gitops_target_ends_delivered_and_a_cancel_closes_its_change_request() {
    let Some(app) = attach_app().await else {
        return;
    };
    let mut alice = app.sign_in(&unique("kube")).await;
    enterprise_team(&app, &mut alice).await;
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let name = format!("gitops-{tag}");
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = fake
        .fake()
        .create_with("fake-org", &name, &[("README.md", "# fleet\n")])
        .expect("a fresh repository");
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(
                json!({ "name": "fleet", "connection": con["id"], "host": "fake",
                         "repository": format!("fake-org/{name}"), "path": "apps" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("gitops-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let image = |n: char| format!("registry.test/web@sha256:{}", n.to_string().repeat(64));
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": image('a') }, "placement": { "target": target["id"] },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap().to_owned();
    let pool = app.assembled.state.pool.clone();
    // The first release: one change request; the rollout waits for it.
    let (dpl, program) = start(&mut alice, &id).await;
    app.drive_program(&program).await;
    assert_eq!(row(&mut alice, &dpl).await["status"], "building");
    let requests = fake.fake().change_requests(&repo);
    assert_eq!(requests.len(), 1, "{requests:?}");
    due(&pool, &program).await;
    app.drive_program(&program).await;
    assert_eq!(
        row(&mut alice, &dpl).await["status"],
        "building",
        "still open: still waiting"
    );
    let merge = fake
        .fake()
        .merge_change_request(&repo, requests[0].number)
        .unwrap();
    let mut first = Value::Null;
    for _ in 0..super::looks(200) {
        due(&pool, &program).await;
        app.drive_program(&program).await;
        first = row(&mut alice, &dpl).await;
        if first["status"] != "building" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(
        first["status"], "unknown",
        "delivered, never ready: {first}"
    );
    assert!(
        first["message"]
            .as_str()
            .is_some_and(|m| m.contains(&format!("merged {merge}"))),
        "{first}"
    );
    let (_, resource) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(
        resource["current_release_id"], first["releaseId"],
        "the delivered release is current: {resource}"
    );
    let main = fake.fake().files_at(&repo, "main");

    // The second release, canceled while its change request is open.
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "image": image('b') } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (dpl, program) = start(&mut alice, &id).await;
    app.drive_program(&program).await;
    let requests = fake.fake().change_requests(&repo);
    assert_eq!(requests.len(), 2, "{requests:?}");
    let second = requests.iter().map(|r| r.number).max().unwrap();
    let (status, canceled) = alice
        .call(Method::POST, &format!("/v1/deployments/{dpl}/cancel"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{canceled}");
    let mut ended = Value::Null;
    for _ in 0..super::looks(200) {
        due(&pool, &program).await;
        app.drive_program(&program).await;
        ended = row(&mut alice, &dpl).await;
        if ended["status"] != "building" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(ended["status"], "canceled", "{ended}");
    let closed = fake
        .fake()
        .change_requests(&repo)
        .into_iter()
        .find(|r| r.number == second)
        .unwrap();
    assert_eq!(closed.state, "closed", "{closed:?}");
    let comments = fake.fake().change_request_comments(&repo, second);
    assert!(
        comments
            .first()
            .is_some_and(|c| c.starts_with("Canceled in Ever One")),
        "{comments:?}"
    );
    assert_eq!(
        fake.fake().change_requests(&repo).len(),
        2,
        "nothing was put back: no revert proposed"
    );
    assert_eq!(
        fake.fake().files_at(&repo, "main"),
        main,
        "the target branch never saw the canceled release"
    );
    let (_, resource) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(resource["current_release_id"], first["releaseId"]);

    // The third release's change request names the one it follows.
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "image": image('c') } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (_, program) = start(&mut alice, &id).await;
    app.drive_program(&program).await;
    let third = fake
        .fake()
        .change_requests(&repo)
        .into_iter()
        .map(|r| r.number)
        .max()
        .unwrap();
    assert!(third > second);
    let body = fake
        .fake()
        .change_request_body(&repo, third)
        .unwrap_or_default();
    assert!(
        body.contains(&format!("\n\nSupersedes #{second}, whose rollout ended")),
        "{body}"
    );
}

/// `kubernetes.gitops_update` and `auto_merge` (spec 028 Q-H07-3: a per-target opt-in): the
/// controller, `auto_merge` and the observer change; the path does not (an unknown field); with
/// `auto_merge` a release's change request is merged as soon as it is opened, and the target says
/// `unknown` with `delivered` without a person merging.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gitops_target_that_merges_its_own_change_requests() {
    use ever_one_deploy_api::workload::Workload;
    use ever_one_deploy_api::workload_target::{
        IdempotencyKey, ProcessState, Subject, TargetCx, TargetKind, TargetRow, WorkloadTargets,
    };
    let Some(app) = attach_app().await else {
        return;
    };
    let mut alice = app.sign_in(&unique("kube")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let ws: ever_one_core::WorkspaceId = team.parse().unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let name = format!("gitops-{tag}");
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = fake
        .fake()
        .create_with("fake-org", &name, &[("README.md", "# fleet\n")])
        .expect("a fresh repository");
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(
                json!({ "name": "fleet", "connection": con["id"], "host": "fake",
                         "repository": format!("fake-org/{name}"), "path": "apps" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let id = target["id"].as_str().unwrap().to_owned();
    assert_eq!(target["auto_merge"], false);

    let (status, refused) = alice
        .call(
            Method::PATCH,
            &format!("/v1/kubernetes/gitops/{id}"),
            Some(json!({ "path": "elsewhere" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the path stays: {refused}");
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/kubernetes/gitops/{id}"),
            Some(json!({ "auto_merge": true, "controller": "flux" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        (
            &updated["auto_merge"],
            &updated["controller"],
            &updated["path"]
        ),
        (&json!(true), &json!("flux"), &json!("apps")),
        "{updated}"
    );

    let row = TargetRow::new(&id, TargetKind::Gitops, "fleet");
    let adapter = app
        .assembled
        .composition
        .host
        .resources()
        .get::<WorkloadTargets>()
        .and_then(|t| t.get(TargetKind::Gitops))
        .expect("the gitops adapter is registered");
    let subject = Subject::new(
        ws,
        format!("prj_{tag}"),
        format!("env_{tag}"),
        format!("res_{tag}"),
    );
    let workload: Workload = serde_json::from_value(json!({ "processes": [{
        "name": "web", "replicas": 1,
        "image": { "registry": "registry.test", "repository": "web",
                   "digest": format!("sha256:{}", "b".repeat(64)) } }] }))
    .unwrap();
    let cx = TargetCx::new();
    let observed = adapter.observe(&cx, &row, &subject).await.unwrap();
    let plan = adapter.plan(&cx, &row, &workload, &observed).await.unwrap();
    adapter
        .apply(&cx, &row, &plan, IdempotencyKey::derived("auto:1"))
        .await
        .unwrap();
    let requests = fake.fake().change_requests(&repo);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].state, "merged",
        "merged by Ever One: {requests:?}"
    );
    let now = adapter.observe(&cx, &row, &subject).await.unwrap();
    assert_eq!(now.processes[0].state, ProcessState::Unknown);
    assert!(
        now.processes[0]
            .conditions
            .iter()
            .any(|c| c.kind == "delivered"),
        "delivered without a person: {now:?}"
    );
}
