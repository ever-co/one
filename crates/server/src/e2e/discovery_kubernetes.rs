//! Attached clusters as a discovery source end to end (spec 080 / H59) on the assembled app and
//! real Postgres, against the stand-in API server: a cluster attached as the Kubernetes tests
//! attach one (two prepared namespaces) is a place; the stand-in answers as the published access
//! does (no cluster-wide list of workloads, the workloads role in each prepared namespace, no
//! `DaemonSets`); a scan through `/v1/discovery/scans` lists its workloads, release, routes,
//! schedule and claims with their links; a grant that goes away ages nothing, while an object that
//! really went goes `gone`; adopting a workload sends nothing to the cluster; another workspace
//! finds none of it; and MCP lists the discovery tools with the hints a client asks its person by.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use ever_one_k8s_apply::testing::{FakeApiServer, Recorded};
use ever_one_plugin_kubernetes::rbac::{RULES, Role};
use serde_json::{Value, json};

use super::kubernetes::{PLANTED, cluster, enterprise_team, kubeconfig, published};
use super::{Client, app_with, unique};

/// What a Helm release record's data holds: it must reach no answer.
const DATA_SENTINEL: &str = "H4sIAAAAAAAC-e2e-release-sentinel-41ad";

/// The collections a scan lists.
const DISCOVERY: &[&str] = &[
    "deployments",
    "statefulsets",
    "daemonsets",
    "secrets",
    "ingresses",
    "httproutes",
    "services",
    "cronjobs",
    "persistentvolumeclaims",
];

/// `(group, namespace, resource)` of a collection path (`/apis/apps/v1/namespaces/shop/…`).
fn collection(path: &str) -> Option<(&str, Option<&str>, &str)> {
    let (group, rest) = if let Some(rest) = path.strip_prefix("/api/v1/") {
        ("", rest)
    } else {
        let mut parts = path.strip_prefix("/apis/")?.splitn(3, '/');
        let group = parts.next()?;
        let _version = parts.next()?;
        (group, parts.next()?)
    };
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        ["namespaces", namespace, resource] => Some((group, Some(*namespace), *resource)),
        [resource] => Some((group, None, *resource)),
        _ => None,
    }
}

/// Whether the published access lists `resource` of `group`: cluster-wide through the cluster
/// role, in a prepared namespace through the workloads role bound there.
fn granted(group: &str, resource: &str, namespaced: bool) -> bool {
    RULES.iter().any(|rule| {
        rule.group == group
            && rule.resources.contains(&resource)
            && rule.verbs.contains(&"list")
            && match rule.role {
                Role::Cluster => !namespaced,
                Role::Workloads => namespaced,
            }
    })
}

/// The stand-in's switches: whether the workloads role is still bound in `billing`, whether
/// the `ledger` deployment there still exists, and whether listing it fails this time.
#[derive(Clone)]
struct Switches {
    billing: Arc<AtomicBool>,
    ledger: Arc<AtomicBool>,
    failing: Arc<AtomicBool>,
}

/// A cluster with the namespaces `shop` and `billing` prepared; it answers what the published
/// access may read (403 for the rest), and everything else as the attach tests' cluster answers.
fn shop(
    switches: Switches,
) -> impl Fn(&Recorded) -> Option<(StatusCode, Value)> + Send + Sync + 'static {
    let base = cluster(published(&[]));
    move |call: &Recorded| {
        let forbidden = || {
            Some((
                StatusCode::FORBIDDEN,
                json!({ "kind": "Status", "code": 403 }),
            ))
        };
        let Some((group, namespace, resource)) = collection(&call.path) else {
            return base(call);
        };
        if !DISCOVERY.contains(&resource) {
            return base(call);
        }
        let prepared = matches!(namespace, Some("shop"))
            || (namespace == Some("billing") && switches.billing.load(Ordering::SeqCst));
        if !granted(group, resource, namespace.is_some()) || (namespace.is_some() && !prepared) {
            return forbidden();
        }
        let list = |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
        if namespace == Some("billing") {
            return match resource {
                "deployments" if switches.failing.load(Ordering::SeqCst) => Some((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "kind": "Status", "code": 500 }),
                )),
                "deployments" if switches.ledger.load(Ordering::SeqCst) => list(json!([{
                    "metadata": { "namespace": "billing", "name": "ledger" },
                    "spec": { "replicas": 1, "template": { "metadata": { "labels": { "app": "ledger" } },
                        "spec": { "containers": [{ "name": "app", "image": "ghcr.io/acme/ledger:2.0" }] } } },
                    "status": { "readyReplicas": 1 }
                }])),
                _ => list(json!([])),
            };
        }
        let helm = json!({ "meta.helm.sh/release-name": "shop", "meta.helm.sh/release-namespace": "shop" });
        match call.path.as_str() {
            "/apis/apps/v1/namespaces/shop/deployments" => list(json!([{
                "metadata": { "namespace": "shop", "name": "web", "annotations": helm,
                              "labels": { "helm.sh/chart": "shop-1.4.2" } },
                "spec": { "replicas": 2, "template": {
                    "metadata": { "labels": { "app": "web" } },
                    "spec": { "containers": [{ "name": "app", "image": "ghcr.io/acme/shop:1.4.2" }],
                              "volumes": [{ "name": "u", "persistentVolumeClaim": { "claimName": "uploads" } }] } } },
                "status": { "readyReplicas": 2 }
            }])),
            "/apis/apps/v1/namespaces/shop/statefulsets" => list(json!([{
                "metadata": { "namespace": "shop", "name": "pg" },
                "spec": { "replicas": 1, "template": {
                    "metadata": { "labels": { "app": "pg" } },
                    "spec": { "containers": [{ "name": "pg", "image": "postgres:16.4" }] } } },
                "status": { "readyReplicas": 1 }
            }])),
            "/api/v1/namespaces/shop/secrets" => list(json!([{
                "metadata": { "namespace": "shop", "name": "sh.helm.release.v1.shop.v3",
                              "labels": { "owner": "helm", "name": "shop", "status": "deployed", "version": "3" } },
                "data": { "release": DATA_SENTINEL }
            }])),
            "/apis/networking.k8s.io/v1/namespaces/shop/ingresses" => list(json!([{
                "metadata": { "namespace": "shop", "name": "web" },
                "spec": { "rules": [{ "host": "shop.example.com", "http": { "paths": [
                    { "path": "/", "backend": { "service": { "name": "web", "port": { "number": 80 } } } }
                ] } }] }
            }])),
            "/api/v1/namespaces/shop/services" => list(json!([{
                "metadata": { "namespace": "shop", "name": "web" }, "spec": { "selector": { "app": "web" } }
            }])),
            "/apis/batch/v1/namespaces/shop/cronjobs" => list(json!([{
                "metadata": { "namespace": "shop", "name": "nightly" },
                "spec": { "schedule": "0 3 * * *", "jobTemplate": { "spec": { "template": { "spec": {
                    "containers": [{ "name": "dump", "image": "postgres:16.4" }] } } } } }
            }])),
            "/api/v1/namespaces/shop/persistentvolumeclaims" => list(json!([{
                "metadata": { "namespace": "shop", "name": "uploads" },
                "spec": { "storageClassName": "standard", "resources": { "requests": { "storage": "5Gi" } } },
                "status": { "phase": "Bound" }
            }])),
            _ => list(json!([])),
        }
    }
}

/// Scans `target` now; the scan's answer.
async fn scan(client: &mut Client, target: &str) -> Value {
    let (status, scan) = client
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "kubernetes", "source_id": target })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{scan}");
    scan
}

/// The keys of `target`'s gone items.
async fn gone(client: &mut Client, target: &str) -> Vec<String> {
    let (status, listed) = client
        .call(
            Method::GET,
            &format!("/v1/discovery/items?source=kubernetes:{target}&gone=true&limit=500"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["key"].as_str().map(str::to_owned))
        .collect()
}

/// A grant that goes away ages nothing it used to show; an object that really went goes
/// `gone` after two scans (the control).
async fn revoking_a_grant_ages_nothing(alice: &mut Client, target: &str, switches: &Switches) {
    const LEDGER: &str = "k8s.workload:billing/Deployment/ledger";
    switches.billing.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        let partial = scan(alice, target).await;
        assert_eq!(partial["status"], "partial", "{partial}");
    }
    assert!(
        !gone(alice, target).await.contains(&LEDGER.to_owned()),
        "a namespace that could not be read ages nothing"
    );
    switches.billing.store(true, Ordering::SeqCst);
    switches.ledger.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        scan(alice, target).await;
    }
    assert_eq!(gone(alice, target).await, [LEDGER], "the control");
}

fn by_key<'a>(items: &'a [Value], key: &str) -> &'a Value {
    items
        .iter()
        .find(|i| i["key"] == key)
        .unwrap_or_else(|| panic!("{key} not in {items:?}"))
}

fn links(item: &Value, rel: &str) -> Vec<String> {
    item["links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["rel"] == rel)
        .filter_map(|l| l["to"].as_str().map(str::to_owned))
        .collect()
}

/// A first look that missed a namespace is no look. `billing`'s Deployments list fails at the
/// place's first scan, so the probe reports that failure and keeps nothing `shop` listed; the next
/// good scan is the probe's first look, and what it finds, `billing`'s `ledger` among it, tells
/// nobody. Had the first scan kept `shop`'s Deployment, the probe would have looked, and `ledger`
/// would tell `found`, which workflow triggers fire on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_look_that_missed_a_namespace_tells_no_found_after_it() {
    const LEDGER: &str = "k8s.workload:billing/Deployment/ledger";
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true },
                "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let fake = FakeApiServer::new();
    let switches = Switches {
        billing: Arc::new(AtomicBool::new(true)),
        ledger: Arc::new(AtomicBool::new(true)),
        failing: Arc::new(AtomicBool::new(true)),
    };
    fake.answer_with(shop(switches.clone()));
    let (server, ca) = fake.serve_tls().await;
    let mut alice = app.sign_in(&unique("kdisc-look")).await;
    let ws = enterprise_team(&app, &mut alice).await;
    let name = format!(
        "look-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(
                json!({ "name": name, "kubeconfig": kubeconfig(&server, &ca, PLANTED),
                        "namespace_scope": "precreated", "namespaces": ["shop", "billing"] }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    let target = attached["id"].as_str().unwrap().to_owned();
    app.drive_program(attached["program"].as_str().unwrap())
        .await;

    let first = scan(&mut alice, &target).await;
    assert_eq!(first["status"], "partial", "{first}");
    switches.failing.store(false, Ordering::SeqCst);
    let second = scan(&mut alice, &target).await;
    assert_eq!(second["status"], "ok", "{second}");
    let found: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox
          WHERE topic = $1 AND event_type = 'discovery.item.found' AND data->>'scan' = $2
          ORDER BY seq",
    )
    .bind(format!("discovery:{ws}"))
    .bind(second["id"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert!(found.iter().any(|d| d["key"] == LEDGER), "{found:?}");
    assert!(
        found
            .iter()
            .all(|d| d["first_look"] == true && d["quiet"] == true),
        "the probe's first look tells nobody: {found:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one story, told in order")]
async fn a_cluster_is_a_place_whose_scan_lists_its_workloads_and_adopting_one_changes_nothing() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true },
                "discovery": { "on_demand_interval_seconds": 0 } }),
    )
    .await
    else {
        return;
    };
    let fake = FakeApiServer::new();
    let switches = Switches {
        billing: Arc::new(AtomicBool::new(true)),
        ledger: Arc::new(AtomicBool::new(true)),
        failing: Arc::new(AtomicBool::new(false)),
    };
    fake.answer_with(shop(switches.clone()));
    let (server, ca) = fake.serve_tls().await;
    let mut alice = app.sign_in(&unique("kdisc")).await;
    enterprise_team(&app, &mut alice).await;
    let name = format!(
        "shop-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(
                json!({ "name": name, "kubeconfig": kubeconfig(&server, &ca, PLANTED),
                        "namespace_scope": "precreated", "namespaces": ["shop", "billing"] }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    let target = attached["id"].as_str().unwrap().to_owned();
    app.drive_program(attached["program"].as_str().unwrap())
        .await;

    // The cluster is a place of the workspace, online.
    let (status, sources) = alice.call(Method::GET, "/v1/discovery/sources", None).await;
    assert_eq!(status, StatusCode::OK, "{sources}");
    let place = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "kubernetes" && s["id"] == target.as_str())
        .unwrap_or_else(|| panic!("{sources}"))
        .clone();
    assert_eq!(place["online"], true, "{place}");
    assert_eq!(place["name"], name.as_str());
    assert!(
        sources["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["id"] == "k8s.workload" && k["adoptable"] == true),
        "the plugin registered its kinds"
    );

    // A scan through the discovery plugin.
    let _attach_calls = fake.take();
    let (status, scan) = alice
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "kubernetes", "source_id": target })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{scan}");
    assert_eq!(scan["status"], "ok", "{scan}");
    // What the published access gives: workloads read namespace by namespace, no daemon sets.
    let probe = |id: &str| {
        scan["probes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .unwrap_or_else(|| panic!("no {id} in {scan}"))
            .clone()
    };
    let deployments = probe("k8s.workloads.deployments.namespaced");
    assert_eq!(deployments["status"], "ok", "{deployments}");
    assert!(
        deployments["note"]
            .as_str()
            .unwrap()
            .contains("read in 2 of 2 namespaces")
    );
    let daemonsets = probe("k8s.workloads.daemonsets");
    assert_eq!(daemonsets["status"], "skipped", "{daemonsets}");
    assert!(
        daemonsets["note"]
            .as_str()
            .unwrap()
            .contains("may not list daemonsets.apps")
    );
    let read = fake.take();
    assert!(!read.is_empty());
    assert!(
        read.iter().all(|c| c.method == Method::GET),
        "a scan only reads: {read:?}"
    );
    assert!(
        read.iter()
            .all(|c| c.authorization.as_deref() == Some(&format!("Bearer {PLANTED}"))),
        "through the cluster's own sealed credential"
    );
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/discovery/items?source=kubernetes:{target}&limit=500"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed["items"].as_array().unwrap().clone();
    let web = by_key(&items, "k8s.workload:shop/Deployment/web");
    assert_eq!(web["kind"], "k8s.workload");
    assert_eq!(web["state"], "running");
    assert_eq!(links(web, "part_of"), ["k8s.release:shop/shop"]);
    assert_eq!(links(web, "mounts"), ["k8s.claim:shop/uploads"]);
    let release = by_key(&items, "k8s.release:shop/shop");
    assert_eq!(release["attrs"]["revision"], 3);
    assert_eq!(release["attrs"]["chart"], "shop-1.4.2");
    let route = by_key(&items, "k8s.route:shop/ingress/web");
    assert_eq!(
        links(route, "routes_to"),
        ["k8s.workload:shop/Deployment/web"]
    );
    assert_eq!(by_key(&items, "k8s.job:shop/nightly")["kind"], "k8s.job");
    assert_eq!(
        by_key(&items, "k8s.claim:shop/uploads")["kind"],
        "k8s.claim"
    );
    let database = by_key(&items, "database:postgres/k8s.workload:shop/StatefulSet/pg");
    assert_eq!(database["role"]["product"], "postgres");
    assert!(
        !listed.to_string().contains(DATA_SENTINEL),
        "a release record's data reached an answer"
    );
    assert!(!listed.to_string().contains(PLANTED));

    // The plan offers status only and says why; adopting sends nothing to the cluster.
    let web_id = web["id"].as_str().unwrap().to_owned();
    let (status, plan) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [web_id] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let planned = &plan["plans"][0];
    assert_eq!(planned["verbs"], json!(["status"]), "{plan}");
    assert_eq!(planned["changes_at_place"], "nothing");
    assert_eq!(
        planned["verbs_note"],
        "control of cluster workloads comes with the Kubernetes target"
    );
    let missing: Vec<&str> = planned["missing"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["verb"].as_str())
        .collect();
    assert_eq!(missing, ["logs", "restart"]);
    // A claim only describes storage: it cannot be adopted on its own.
    let claim_id = by_key(&items, "k8s.claim:shop/uploads")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, refused) = alice
        .call(
            Method::POST,
            "/v1/discovery/plans",
            Some(json!({ "items": [claim_id] })),
        )
        .await;
    assert_eq!(
        refused["refused"][0]["reason"], "not_adoptable",
        "{refused}"
    );
    let (status, adopted) = alice
        .call(
            Method::POST,
            "/v1/discovery/adoptions",
            Some(json!({ "items": [web_id], "digest": plan["digest"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let adoption = adopted["adoptions"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(adopted["adoptions"][0]["effect"], "none");
    let (status, active) = alice
        .call(Method::GET, "/v1/discovery/adoptions", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(active["adoptions"][0]["id"], adoption.as_str());
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/discovery/adoptions/{adoption}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, active) = alice
        .call(Method::GET, "/v1/discovery/adoptions", None)
        .await;
    assert_eq!(active["adoptions"], json!([]), "{active}");
    let (_, released) = alice
        .call(Method::GET, "/v1/discovery/adoptions?active=false", None)
        .await;
    assert_eq!(
        released["adoptions"][0]["id"],
        adoption.as_str(),
        "{released}"
    );
    assert!(
        fake.take().is_empty(),
        "planning, adopting and releasing sent nothing to the cluster"
    );

    revoking_a_grant_ages_nothing(&mut alice, &target, &switches).await;
    let _rescans = fake.take();

    // Another workspace finds none of it.
    let mut bob = app.sign_in(&unique("kdisc-b")).await;
    let (status, _) = bob
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": "Elsewhere" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/discovery/scans",
            Some(json!({ "source_kind": "kubernetes", "source_id": target })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(fake.take().is_empty(), "nothing reached the cluster");
    let (_, theirs) = bob.call(Method::GET, "/v1/discovery/sources", None).await;
    assert!(
        !theirs.to_string().contains(&target),
        "another workspace's cluster is not its place: {theirs}"
    );
    let (status, _) = bob
        .call(Method::GET, &format!("/v1/discovery/items/{web_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // MCP: the discovery tools, read-only where they only read, the release destructive.
    let rpc = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let (status, _) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                1,
                "initialize",
                json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": { "name": "e2e", "version": "0" } }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, tools) = alice
        .call(Method::POST, "/mcp", Some(rpc(2, "tools/list", json!({}))))
        .await;
    let tools = tools["result"]["tools"].as_array().unwrap().clone();
    let hints = |name: &str| {
        let tool = tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not a tool"));
        (
            tool["annotations"]["readOnlyHint"].as_bool().unwrap(),
            tool["annotations"]["destructiveHint"].as_bool().unwrap(),
        )
    };
    for read in [
        "discovery__sources",
        "discovery__scans__list",
        "discovery__scans__get",
        "discovery__items__list",
        "discovery__items__get",
        "discovery__adoptions__list",
        "discovery__plan",
        "discovery__inspect",
    ] {
        assert_eq!(hints(read), (true, false), "{read}");
    }
    assert_eq!(hints("discovery__scan"), (false, false));
    assert_eq!(hints("discovery__adopt"), (false, false));
    assert_eq!(hints("discovery__release"), (false, true));
    // A verb that changes what runs is never read-only on any surface.
    assert_eq!(hints("discovery__act"), (false, true));
    // A tool call reads the same items.
    let (_, called) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                3,
                "tools/call",
                json!({ "name": "discovery__items__list",
                        "arguments": { "source": format!("kubernetes:{target}"), "kind": "k8s.release" } }),
            )),
        )
        .await;
    assert_eq!(called["result"]["isError"], false, "{called}");
    assert_eq!(
        called["result"]["structuredContent"]["items"][0]["key"],
        "k8s.release:shop/shop"
    );
}
