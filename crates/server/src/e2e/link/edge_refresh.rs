//! Spec 027 / H06 decision 16: a binding change reaches the nodes without a rollout.
//! The `node` adapter keeps the edge scope it sent each node (`p_target_node.edge_scopes`); a
//! domain bound to a route, or unbound, queues `domains.edge-refresh`, which sends the scope again
//! with the route's hosts as they are now (a newer generation, the same upstreams), and what the
//! node serves follows (`p_domains.served_hosts`). A refresh that changes nothing sends nothing; a
//! destroyed workload's scope is forgotten. The node's edge here records what it is sent.
//!
//! Decision 9: a certificate the team uploads for the bound domain is served on the
//! node instead of ACME: the route splits into the generated host (ACME) and the domain (the
//! uploaded certificate, sent with its key), and the scope kept has no key. Removing it sends the
//! route back to ACME.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, PlanAction, Subject, TargetCx, TargetDirectory, TargetKind, WorkloadTargets,
};
use ever_one_node_proto::{Command, Outcome};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{CommandHandler, Handlers, Transport};
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// A route as sent: its id after the workload route's (`~<certificate>`), its TLS kind, its hosts.
type SentRoute = (String, String, Vec<String>);

/// A certificate as sent: its hosts and its key.
type SentCertificate = (Vec<Value>, String);

/// The node's edge: takes every scope and keeps what it was sent.
#[derive(Default)]
struct Recorded(Mutex<Vec<Value>>);

#[async_trait]
impl CommandHandler for Recorded {
    async fn handle(&self, command: &Command) -> Outcome {
        self.0.lock().unwrap().push(command.payload.clone());
        Outcome::Ok {
            value: json!({ "generation": command.payload["state"]["generation"] }),
        }
    }
}

impl Recorded {
    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// The last scope sent: each route's id suffix after the workload route's, its TLS kind and
    /// hosts; and each certificate's hosts and key.
    fn routes(&self) -> (Vec<SentRoute>, Vec<SentCertificate>) {
        let all = self.0.lock().unwrap();
        let state = &all.last().unwrap()["state"];
        let routes = state["http_routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let id = r["id"].as_str().unwrap();
                (
                    id.split_once('~')
                        .map(|(_, c)| c.to_owned())
                        .unwrap_or_default(),
                    r["tls"]["kind"].as_str().unwrap_or_default().to_owned(),
                    r["hosts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|h| h.as_str().unwrap().to_owned())
                        .collect(),
                )
            })
            .collect();
        let certificates = state["certificates"]
            .as_array()
            .map(|cs| {
                cs.iter()
                    .map(|c| {
                        (
                            c["hosts"].as_array().unwrap().clone(),
                            c["key_pem"].as_str().unwrap().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        (routes, certificates)
    }

    /// The last scope sent: its generation and its one route's hosts.
    fn last(&self) -> (u64, Vec<String>) {
        let all = self.0.lock().unwrap();
        let state = &all.last().unwrap()["state"];
        let hosts = state["http_routes"]
            .as_array()
            .unwrap()
            .first()
            .map(|r| {
                r["hosts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|h| h.as_str().unwrap().to_owned())
                    .collect()
            })
            .unwrap_or_default();
        (state["generation"].as_u64().unwrap(), hosts)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_binding_change_sends_the_nodes_scope_again_without_a_rollout() {
    let scratch = std::env::temp_dir().join(format!("one-edgerefresh-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("edgerefresh")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let edge = Arc::new(Recorded::default());
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new().with(ever_one_node_proto::command::EDGE_APPLY, edge.clone()),
        Some(Arc::new(FakeEngine::new())),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(pool)
            .await
            .unwrap();

    let t = tag();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("refresh-{t}"), "kind": "app" })),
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
                "spec": {
                    "image": "ghcr.io/acme/shop:1.4",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }]
                },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();

    let resources = app.assembled.composition.host.resources();
    let adapter = resources
        .get::<WorkloadTargets>()
        .unwrap()
        .require(TargetKind::Node)
        .unwrap();
    let target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    let subject = Subject::new(
        target.workspace.unwrap(),
        project["id"].as_str().unwrap(),
        environment.as_str(),
        resource_id.as_str(),
    );
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": {
                "registry": "ghcr.io", "repository": "acme/shop",
                "digest": format!("sha256:{}", "a".repeat(64)),
            },
            "ports": [{ "name": "http", "port": 8080 }],
            "replicas": 1,
        }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    }))
    .unwrap();

    // The rollout: the node is sent the scope with the route's generated host.
    let cx = TargetCx::new();
    let rollout_key = IdempotencyKey::derived(&format!("e2e-edgerefresh-{t}"));
    let observed = adapter.observe(&cx, &target, &subject).await.unwrap();
    let plan = adapter
        .plan(&cx, &target, &workload, &observed)
        .await
        .unwrap();
    let mut applied = false;
    for _ in 0..crate::e2e::looks(200) {
        match adapter
            .apply(&cx, &target, &plan, rollout_key.clone())
            .await
        {
            Ok(_) => {
                applied = true;
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    assert!(applied, "the apply never finished");
    assert_eq!(edge.count(), 1);
    let (first, hosts) = edge.last();
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    let generated = hosts[0].clone();
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_target_node.edge_scopes WHERE target_id = $1 AND resource = $2",
    )
    .bind(&target_id)
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, 1, "the scope sent is kept");
    let active = adapter.observe(&cx, &target, &subject).await.unwrap();
    assert_eq!(active.routes.len(), 1);
    assert!(active.routes[0].hash.is_some());
    let unchanged = adapter
        .plan(&cx, &target, &workload, &active)
        .await
        .unwrap();
    assert_eq!(unchanged.routes[0].action, PlanAction::Noop);
    let mut changed = workload.clone();
    changed.routes[0].path = "/changed".into();
    let delta = adapter.plan(&cx, &target, &changed, &active).await.unwrap();
    assert_ne!(delta.routes[0].action, PlanAction::Noop);

    // A verified domain is bound to the route: a refresh is queued, and it sends the scope again
    // with both hosts, newer, without a rollout.
    let domain = format!("shop-{t}.example.com");
    let (status, d) = owner
        .call(Method::POST, "/v1/domains", Some(json!({ "name": domain })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verified', verified_at = now() WHERE name = $1",
    )
    .bind(&domain)
    .execute(pool)
    .await
    .unwrap();
    let (status, bound) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(json!({ "input": {
                "name": domain, "resource": resource_id, "environment": environment, "route": "web"
            } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_job WHERE kind = 'domains.edge-refresh' AND payload->>'resource' = $1",
    )
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(queued >= 1, "the bind queued a refresh");
    // Run here, not by a drain: parallel tests' drains would take each other's jobs.
    let refresh = app.jobs.handler("domains.edge-refresh").unwrap();
    let payload = json!({
        "workspace": subject.workspace.to_string(), "environment": environment,
        "resource": resource_id,
    });
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), 2, "sent again");
    let (second, hosts) = edge.last();
    assert!(second > first, "a newer generation");
    let mut want = vec![generated.clone(), domain.clone()];
    want.sort();
    let mut got = hosts.clone();
    got.sort();
    assert_eq!(got, want);
    let served: Vec<String> = sqlx::query_scalar(
        "SELECT host FROM p_domains.served_hosts WHERE target_id = $1 ORDER BY host",
    )
    .bind(&target_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(served, want, "what the node serves follows");

    // Nothing changed: nothing is sent.
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), 2);

    // The team uploads a certificate for the domain: the node serves the domain with it and the
    // generated host by ACME; the scope kept holds no key.
    let key = rcgen::KeyPair::generate().unwrap();
    let chain = rcgen::CertificateParams::new(vec![domain.clone()])
        .unwrap()
        .self_signed(&key)
        .unwrap()
        .pem();
    let key_pem = key.serialize_pem();
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.certificate-upload",
            Some(json!({ "input": {
                "host": domain, "chain_pem": chain,
                "key_pem": rcgen::KeyPair::generate().unwrap().serialize_pem()
            } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "another key: {refused}");
    let (status, uploaded) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.certificate-upload",
            Some(json!({ "input": { "host": domain, "chain_pem": chain, "key_pem": key_pem } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    assert!(!uploaded.to_string().contains("PRIVATE KEY"), "{uploaded}");
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), 3, "sent again with the certificate");
    let (routes, certificates) = edge.routes();
    let crt = uploaded["id"].as_str().unwrap().to_owned();
    assert_eq!(
        routes,
        vec![
            (String::new(), "acme".to_owned(), vec![generated.clone()]),
            (crt.clone(), "certificate".to_owned(), vec![domain.clone()]),
        ]
    );
    // The key as uploaded (an action's input is trimmed: no trailing newline).
    let certificates: Vec<_> = certificates
        .into_iter()
        .map(|(hosts, key)| (hosts, key.trim().to_owned()))
        .collect();
    assert_eq!(
        certificates,
        vec![(vec![json!(domain)], key_pem.trim().to_owned())]
    );
    let stored: Value = sqlx::query_scalar(
        "SELECT state FROM p_target_node.edge_scopes WHERE target_id = $1 AND resource = $2",
    )
    .bind(&target_id)
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!stored.to_string().contains("PRIVATE KEY"), "no key kept");
    let (status, listed) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.certificates",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["host"] == domain.as_str() && c["source"] == "uploaded"),
        "{listed}"
    );
    assert!(!listed.to_string().contains("PRIVATE KEY"));

    // Removed: the domain goes back to ACME, on the route's own id.
    let (status, _) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.certificate-remove",
            Some(json!({ "input": { "host": domain } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), 4);
    assert_eq!(
        adapter
            .observe(&cx, &target, &subject)
            .await
            .unwrap()
            .routes,
        active.routes
    );
    let (routes, certificates) = edge.routes();
    assert_eq!(routes.len(), 1, "{routes:?}");
    let mut hosts = routes[0].2.clone();
    hosts.sort();
    assert_eq!(hosts, want);
    assert!(certificates.is_empty());

    // Unbound: the scope goes again without the domain.
    let (status, _) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.unbind",
            Some(json!({ "input": { "binding": bound["id"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), 5);
    assert_eq!(edge.last().1, vec![generated.clone()]);
    let removed = adapter.observe(&cx, &target, &subject).await.unwrap();
    assert_eq!(
        removed.routes[0].hash, None,
        "lost a previously served host"
    );
    let replay = adapter
        .apply(&cx, &target, &plan, rollout_key)
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(edge.count(), 5);
    assert_eq!(
        adapter
            .observe(&cx, &target, &subject)
            .await
            .unwrap()
            .routes,
        removed.routes
    );
    // A legacy row has no route receipt. A refresh cannot substitute for a new rollout.
    sqlx::query("UPDATE p_target_node.edge_scopes SET route_receipt = NULL WHERE target_id = $1 AND resource = $2")
        .bind(&target_id).bind(&resource_id).execute(pool).await.unwrap();
    let old = adapter.observe(&cx, &target, &subject).await.unwrap();
    assert_eq!(old.routes[0].hash, None);
    let fresh = IdempotencyKey::derived(&format!("e2e-edgerefresh-fresh-{t}"));
    for _ in 0..crate::e2e::looks(200) {
        match adapter.apply(&cx, &target, &plan, fresh.clone()).await {
            Ok(_) => break,
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the fresh apply failed: {e}"),
        }
    }
    assert_eq!(
        adapter
            .observe(&cx, &target, &subject)
            .await
            .unwrap()
            .routes,
        active.routes
    );

    // Destroyed: an empty scope, and nothing kept to send again.
    let destroy_key = IdempotencyKey::derived(&format!("e2e-edgerefresh-destroy-{t}"));
    let mut destroyed = false;
    for _ in 0..crate::e2e::looks(200) {
        match adapter
            .destroy(&cx, &target, &subject, destroy_key.clone())
            .await
        {
            Ok(()) => {
                destroyed = true;
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the destroy failed: {e}"),
        }
    }
    assert!(destroyed, "the destroy never finished");
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_target_node.edge_scopes WHERE target_id = $1 AND resource = $2",
    )
    .bind(&target_id)
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, 0, "a destroyed workload's scope is forgotten");
    let sent = edge.count();
    refresh.run(payload).await;
    assert_eq!(edge.count(), sent, "nothing left to send");
}

/// Decisions 11 and 14a (A-H06-16): verification says where a domain points. A
/// name whose `A` record is Cloudflare's is named proxied, with the offer of the upstream-terminated
/// mode, and stays verified (ownership is its TXT); once the team takes the offer the node serves
/// it over HTTP to the proxy's ranges only (`~upstream`), not by ACME, and back to ACME when it
/// returns. Elsewhere and no address are named too. The fake DNS answers.
#[cfg(feature = "plugin-dns-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_proxied_domain_is_named_and_served_behind_its_proxy() {
    let scratch = std::env::temp_dir().join(format!("one-edgeproxy-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({ "dns-fake": { "enabled": true } })).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("edgeproxy")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let edge = Arc::new(Recorded::default());
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new().with(ever_one_node_proto::command::EDGE_APPLY, edge.clone()),
        Some(Arc::new(FakeEngine::new())),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let t = tag();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("proxy-{t}"), "kind": "app" })),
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
                "spec": {
                    "image": "ghcr.io/acme/shop:1.4",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }]
                },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();
    let resources = app.assembled.composition.host.resources();
    let adapter = resources
        .get::<WorkloadTargets>()
        .unwrap()
        .require(TargetKind::Node)
        .unwrap();
    let target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    let subject = Subject::new(
        target.workspace.unwrap(),
        project["id"].as_str().unwrap(),
        environment.as_str(),
        resource_id.as_str(),
    );
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": {
                "registry": "ghcr.io", "repository": "acme/shop",
                "digest": format!("sha256:{}", "b".repeat(64)),
            },
            "ports": [{ "name": "http", "port": 8080 }],
            "replicas": 1,
        }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    }))
    .unwrap();
    let cx = TargetCx::new();
    let key = IdempotencyKey::derived(&format!("e2e-edgeproxy-{t}"));
    let observed = adapter.observe(&cx, &target, &subject).await.unwrap();
    let plan = adapter
        .plan(&cx, &target, &workload, &observed)
        .await
        .unwrap();
    let mut applied = false;
    for _ in 0..crate::e2e::looks(200) {
        match adapter.apply(&cx, &target, &plan, key.clone()).await {
            Ok(_) => {
                applied = true;
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    assert!(applied, "the apply never finished");
    let (_, hosts) = edge.last();
    let generated = hosts[0].clone();

    // The domain: its TXT proves it, its A record is Cloudflare's.
    let domain = format!("shop-{t}.example.com");
    let (status, d) = owner
        .call(Method::POST, "/v1/domains", Some(json!({ "name": domain })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    let record = |name: &str, kind: &str, values: Value| json!({ "name": name, "type": kind, "values": values });
    for body in [
        record(
            d["challenge"]["record_name"].as_str().unwrap(),
            "TXT",
            json!([d["challenge"]["record_value"]]),
        ),
        record(&domain, "A", json!(["104.21.7.9"])),
    ] {
        let (status, put) = owner
            .call(Method::PUT, "/v1/dns-fake/records", Some(body))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{put}");
    }
    let act = |name: &str, input: Value| {
        (
            format!("/v1/actions/{name}"),
            Some(json!({ "input": input })),
        )
    };
    let (path, body) = act("domains.verify", json!({ "name": domain }));
    let (status, checked) = owner.call(Method::POST, &path, body).await;
    assert_eq!(status, StatusCode::OK, "{checked}");
    assert_eq!(checked["status"], "verified", "ownership is the TXT's");
    let pointing = &checked["pointing"];
    assert_eq!(pointing["state"], "proxied", "{checked}");
    assert_eq!(pointing["proxy"], "cloudflare");
    assert_eq!(pointing["offer"], "upstream-terminated");
    assert_eq!(pointing["addresses"], json!(["104.21.7.9"]));
    assert!(
        pointing["hint"]
            .as_str()
            .unwrap()
            .contains("domains.set-tls"),
        "{pointing}"
    );
    assert_eq!(checked["tls"], json!({ "mode": "acme" }));

    // Bound, it is served by ACME on the node until the team takes the offer.
    let (path, body) = act(
        "domains.bind",
        json!({ "name": domain, "resource": resource_id, "environment": environment, "route": "web" }),
    );
    let (status, bound) = owner.call(Method::POST, &path, body).await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let refresh = app.jobs.handler("domains.edge-refresh").unwrap();
    let payload = json!({
        "workspace": subject.workspace.to_string(), "environment": environment,
        "resource": resource_id,
    });
    refresh.run(payload.clone()).await;
    let mut both = vec![generated.clone(), domain.clone()];
    both.sort();
    let (routes, _) = edge.routes();
    let mut sorted = routes[0].2.clone();
    sorted.sort();
    assert_eq!(
        (routes.len(), routes[0].1.as_str(), sorted),
        (1, "acme", both.clone())
    );

    // Refusals: a range that is not a CIDR; ranges with ACME.
    for (input, why) in [
        (
            json!({ "name": domain, "mode": "upstream-terminated", "trusted": ["nope"] }),
            "not a CIDR",
        ),
        (
            json!({ "name": domain, "mode": "acme", "trusted": ["10.0.0.0/8"] }),
            "ranges with acme",
        ),
    ] {
        let (path, body) = act("domains.set-tls", input);
        let (status, refused) = owner.call(Method::POST, &path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {refused}");
    }

    // The team takes the offer: the proxy's ranges, audited, and the node is sent the domain
    // behind them.
    let (path, body) = act(
        "domains.set-tls",
        json!({ "name": domain, "mode": "upstream-terminated" }),
    );
    let (status, set) = owner.call(Method::POST, &path, body).await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["tls"]["mode"], "upstream-terminated");
    let trusted = set["tls"]["trusted"].as_array().unwrap().clone();
    assert!(trusted.contains(&json!("104.16.0.0/13")), "{set}");
    assert!(trusted.contains(&json!("2606:4700::/32")), "{set}");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'domain.tls_changed' AND target = $1",
    )
    .bind(format!("domain:{domain}"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    refresh.run(payload.clone()).await;
    let (routes, certificates) = edge.routes();
    assert_eq!(
        routes,
        vec![
            (String::new(), "acme".to_owned(), vec![generated.clone()]),
            (
                "upstream".to_owned(),
                "upstream-terminated".to_owned(),
                vec![domain.clone()]
            ),
        ]
    );
    assert!(certificates.is_empty());
    let sent_trusted = {
        let all = edge.0.lock().unwrap();
        all.last().unwrap()["state"]["http_routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"].as_str().unwrap().ends_with("~upstream"))
            .unwrap()["tls"]["trusted"]
            .clone()
    };
    assert_eq!(sent_trusted, Value::Array(trusted));

    // Elsewhere, then no address: named, and still verified.
    for (values, state) in [(json!(["192.0.2.1"]), "elsewhere"), (json!([]), "none")] {
        let (status, put) = owner
            .call(
                Method::PUT,
                "/v1/dns-fake/records",
                Some(record(&domain, "A", values)),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{put}");
        let (path, body) = act("domains.verify", json!({ "name": domain }));
        let (status, checked) = owner.call(Method::POST, &path, body).await;
        assert_eq!(status, StatusCode::OK, "{checked}");
        assert_eq!(checked["status"], "verified");
        assert_eq!(checked["pointing"]["state"], state, "{checked}");
    }
    // Back on ACME; with no proxy in front now, the mode needs its ranges named.
    let (path, body) = act("domains.set-tls", json!({ "name": domain, "mode": "acme" }));
    let (status, back) = owner.call(Method::POST, &path, body).await;
    assert_eq!(status, StatusCode::OK, "{back}");
    let (path, body) = act(
        "domains.set-tls",
        json!({ "name": domain, "mode": "upstream-terminated" }),
    );
    let (status, refused) = owner.call(Method::POST, &path, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no proxy found: {refused}");
    refresh.run(payload).await;
    let (routes, _) = edge.routes();
    let mut sorted = routes[0].2.clone();
    sorted.sort();
    assert_eq!(
        (routes.len(), routes[0].1.as_str(), sorted),
        (1, "acme", both)
    );
}

/// Decision 10c (A-H06-17): a process asks for a certificate by its files. The node
/// is sent the certificate One holds for the host with the process files it goes into
/// (`deliver_to`), and the workload is recorded as taking it; a renewal (here a new upload) sends
/// the scope again with the new certificate to the same files, without a rollout. The agent
/// writes the files (its own test); the node's edge here records what it is sent.
///
/// A certificate a plugin puts for the host of this resource goes to its files ahead of the
/// uploaded one, and never to a route nor another resource; another plugin cannot take the host;
/// withdrawn, the files get the uploaded one again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_certificate_file_gets_the_certificate_and_its_renewal() {
    let scratch = std::env::temp_dir().join(format!("one-edgedeliver-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("edgedeliver")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let edge = Arc::new(Recorded::default());
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new().with(ever_one_node_proto::command::EDGE_APPLY, edge.clone()),
        Some(Arc::new(FakeEngine::new())),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let t = tag();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("deliver-{t}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "db",
                "spec": { "image": "ghcr.io/acme/db:1.0" },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();
    let resources = app.assembled.composition.host.resources();
    let adapter = resources
        .get::<WorkloadTargets>()
        .unwrap()
        .require(TargetKind::Node)
        .unwrap();
    let target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    let subject = Subject::new(
        target.workspace.unwrap(),
        project["id"].as_str().unwrap(),
        environment.as_str(),
        resource_id.as_str(),
    );

    // The team's verified domain with an uploaded certificate.
    let host = format!("db-{t}.example.com");
    let (status, d) = owner
        .call(Method::POST, "/v1/domains", Some(json!({ "name": host })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verified', verified_at = now() WHERE name = $1",
    )
    .bind(&host)
    .execute(pool)
    .await
    .unwrap();
    let upload = |host: String| {
        let key = rcgen::KeyPair::generate().unwrap();
        let chain = rcgen::CertificateParams::new(vec![host.clone()])
            .unwrap()
            .self_signed(&key)
            .unwrap()
            .pem();
        (
            chain.clone(),
            json!({ "input": { "host": host, "chain_pem": chain, "key_pem": key.serialize_pem() } }),
        )
    };
    let (first_chain, body) = upload(host.clone());
    let (status, first) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.certificate-upload",
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");

    // The workload: its process reads the chain and the key from files.
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "db",
            "image": {
                "registry": "ghcr.io", "repository": "acme/db",
                "digest": format!("sha256:{}", "c".repeat(64)),
            },
            "replicas": 1,
            "files": [
                { "mount_path": "/tls/chain.pem", "mode": 292,
                  "certificate": { "host": host, "part": "chain" } },
                { "mount_path": "/tls/key.pem", "mode": 256,
                  "certificate": { "host": host, "part": "key" } },
            ],
        }],
    }))
    .unwrap();
    let cx = TargetCx::new();
    let key = IdempotencyKey::derived(&format!("e2e-edgedeliver-{t}"));
    let observed = adapter.observe(&cx, &target, &subject).await.unwrap();
    let plan = adapter
        .plan(&cx, &target, &workload, &observed)
        .await
        .unwrap();
    let mut applied = false;
    for _ in 0..crate::e2e::looks(200) {
        match adapter.apply(&cx, &target, &plan, key.clone()).await {
            Ok(_) => {
                applied = true;
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    assert!(applied, "the apply never finished");
    let delivered = |edge: &Recorded| {
        let all = edge.0.lock().unwrap();
        let state = &all.last().unwrap()["state"];
        let c = state["certificates"].as_array().unwrap()[0].clone();
        (
            c["id"].as_str().unwrap().to_owned(),
            c["chain_pem"].as_str().unwrap().trim().to_owned(),
            c["deliver_to"].clone(),
        )
    };
    let (id, chain, to) = delivered(&edge);
    assert_eq!(id, first["id"].as_str().unwrap());
    assert_eq!(chain, first_chain.trim());
    let process = format!("{environment}/{resource_id}/db");
    assert_eq!(
        to,
        json!([
            { "process": process, "path": "/tls/chain.pem" },
            { "process": process, "path": "/tls/key.pem" },
        ])
    );
    let recorded: Vec<String> = sqlx::query_scalar(
        "SELECT host FROM p_domains.delivered WHERE resource_id = $1 ORDER BY host",
    )
    .bind(&resource_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(recorded, vec![host.clone()], "the workload takes it");
    let stored: Value = sqlx::query_scalar(
        "SELECT state FROM p_target_node.edge_scopes WHERE target_id = $1 AND resource = $2",
    )
    .bind(&target_id)
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!stored.to_string().contains("PRIVATE KEY"), "no key kept");

    // A renewal: the new certificate goes to the same files, without a rollout.
    let (second_chain, body) = upload(host.clone());
    let (status, second) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.certificate-upload",
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_job WHERE kind = 'domains.edge-refresh' AND payload->>'resource' = $1",
    )
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(queued >= 1, "the renewal queued a refresh");
    let before = edge.count();
    app.jobs
        .handler("domains.edge-refresh")
        .unwrap()
        .run(json!({
            "workspace": subject.workspace.to_string(), "environment": environment,
            "resource": resource_id,
        }))
        .await;
    assert_eq!(edge.count(), before + 1, "sent again");
    let (id, chain, again) = delivered(&edge);
    assert_eq!(id, second["id"].as_str().unwrap());
    assert_eq!(chain, second_chain.trim());
    assert_eq!(again, to);

    // A plugin's certificate for the host of this resource: its files take it first.
    let names = resources.get::<ever_one_edge_api::EdgeNames>().unwrap();
    let leaf = |host: &str| {
        let key = rcgen::KeyPair::generate().unwrap();
        let chain = rcgen::CertificateParams::new(vec![host.to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap()
            .pem();
        (chain, key.serialize_pem())
    };
    let put = |plugin: &str, chain: &str, key: &str| ever_one_edge_api::PluginCertificate {
        workspace: subject.workspace,
        plugin: plugin.into(),
        resource: resource_id.clone(),
        host: host.clone(),
        chain_pem: chain.into(),
        key_pem: key.into(),
    };
    let (private_chain, private_key) = leaf(&host);
    let private = names
        .put_certificate(&put("databases", &private_chain, &private_key))
        .await
        .unwrap();
    let refresh = app.jobs.handler("domains.edge-refresh").unwrap();
    let payload = json!({
        "workspace": subject.workspace.to_string(), "environment": environment,
        "resource": resource_id,
    });
    let before = edge.count();
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), before + 1, "the put sent the scope again");
    let (id, chain, again) = delivered(&edge);
    assert_eq!(
        (id.as_str(), chain.as_str()),
        (private.as_str(), private_chain.trim())
    );
    assert_eq!(again, to);
    // Never on a route, never to another resource.
    let routes = names
        .provided(subject.workspace, std::slice::from_ref(&host), false)
        .await
        .unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].id, second["id"].as_str().unwrap());
    let other = names
        .for_files(
            subject.workspace,
            "res_another",
            std::slice::from_ref(&host),
            false,
        )
        .await
        .unwrap();
    assert_eq!(other[0].id, second["id"].as_str().unwrap());
    // Another plugin cannot take the host; the one that put it can replace it.
    let refused = names
        .put_certificate(&put("someone-else", &private_chain, &private_key))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, ever_one_core::OneError::Conflict(_)),
        "{refused:?}"
    );
    let (next_chain, next_key) = leaf(&host);
    let next = names
        .put_certificate(&put("databases", &next_chain, &next_key))
        .await
        .unwrap();
    assert_ne!(next, private);
    let put_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'certificate.put' AND target = $1",
    )
    .bind(format!("domain:{host}"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(put_events, 2, "each put is audited");
    // Withdrawn: the files get the uploaded one again.
    assert!(
        !names
            .withdraw_certificate(subject.workspace, "someone-else", &host)
            .await
            .unwrap()
    );
    assert!(
        names
            .withdraw_certificate(subject.workspace, "databases", &host)
            .await
            .unwrap()
    );
    refresh.run(payload).await;
    let (id, _, again) = delivered(&edge);
    assert_eq!(id, second["id"].as_str().unwrap());
    assert_eq!(again, to);
}
