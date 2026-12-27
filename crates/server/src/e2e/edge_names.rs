//! Spec 027 / H06: the names a resource's routes answer on servers. A route answers its generated
//! host (decision 12) and the verified domains bound to it; a host its spec names otherwise is not
//! served and says why (A-H06-3). One `(host, path)` answers one route; the refusal names nobody
//! (A-H06-4).

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{app, unique};

/// `domains.routes` for `resource`.
async fn routes(alice: &mut super::Client, resource: &str) -> Value {
    let (status, routes) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.routes",
            Some(json!({ "input": { "resource": resource } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{routes}");
    routes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routes_answer_generated_and_bound_verified_hosts_only() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("edge-names")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Edge {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let verified = format!("shop-{tag}.example.com");
    let pending = format!("pending-{tag}.example.com");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": {
                    "image": "ghcr.io/acme/shop:1.4",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http",
                                 "hosts": [verified, pending] }]
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let resource = web["id"].as_str().unwrap().to_owned();
    let environment = web["environment_id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_default();

    // Two domains of the team: one verified (as a passing DNS check leaves it), one not.
    for name in [&verified, &pending] {
        let (status, d) = alice
            .call(Method::POST, "/v1/domains", Some(json!({ "name": name })))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{d}");
    }
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verified', verified_at = now() WHERE name = $1",
    )
    .bind(&verified)
    .execute(pool)
    .await
    .unwrap();

    // Before any binding: the generated host only; both named hosts refused with why.
    let before = routes(&mut alice, &resource).await;
    let generated = before[0]["generated"].as_str().unwrap().to_owned();
    assert!(
        generated.starts_with(&format!("one-web-shop-{tag}")) && generated.ends_with(".ever.app"),
        "{generated}"
    );
    assert_eq!(before[0]["bound"], json!([]));
    let refused: Vec<String> = before[0]["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["host"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(refused, vec![verified.clone(), pending.clone()]);
    // The same name each time.
    assert_eq!(
        routes(&mut alice, &resource).await[0]["generated"],
        generated
    );

    // An unverified domain is never bound (A-H06-3).
    let bind = |name: &str, route: &str| json!({ "input": { "name": name, "resource": resource, "environment": environment, "route": route } });
    let (status, refusal) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(bind(&pending, "web")),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");

    // The verified one binds; the route answers it.
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(bind(&verified, "web")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let after = routes(&mut alice, &resource).await;
    assert_eq!(after[0]["bound"], json!([verified]));
    let refused: Vec<Value> = after[0]["refused"].as_array().unwrap().clone();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["host"], pending.as_str());

    // One (host, path) answers one route (A-H06-4): the refusal names nobody.
    let (status, conflict) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(bind(&verified, "api")),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert!(!conflict.to_string().contains(&resource), "{conflict}");

    // Unbinding takes the host off the route again.
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.unbind",
            Some(json!({ "input": { "binding": bound["id"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(routes(&mut alice, &resource).await[0]["bound"], json!([]));
}

/// Spec 027 / H06 decision 13 (scenario 4): a wildcard pool domain is proved at its
/// apex; once verified it binds as itself or lets a host one label below it bind; a bound wildcard
/// is served only with a certificate One holds, and its uploaded certificate covers the hosts
/// below it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wildcard_domain_serves_the_hosts_below_it() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("edge-wild")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Wild {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("m-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let apex = format!("m-{tag}.example.com");
    let wildcard = format!("*.{apex}");
    let tenant = format!("t1.{apex}");
    let deep = format!("x.t1.{apex}");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": {
                    "image": "ghcr.io/acme/m:1.0",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [
                        // A spec names hosts, never a wildcard: a wildcard reaches a route by
                        // binding only.
                        { "name": "web", "process": "web", "port": "http" },
                        { "name": "t1", "process": "web", "port": "http", "hosts": [tenant] }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let resource = web["id"].as_str().unwrap().to_owned();
    let environment = web["environment_id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_default();

    // The wildcard is added and proved at its apex; a public suffix's is refused.
    let (status, added) = alice
        .call(
            Method::POST,
            "/v1/domains",
            Some(json!({ "name": wildcard })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["name"], wildcard.as_str());
    assert_eq!(
        added["challenge"]["record_name"],
        format!("_ever-challenge.{apex}")
    );
    for bad in ["*.co.uk", "*.*.example.com"] {
        let (status, refused) = alice
            .call(Method::POST, "/v1/domains", Some(json!({ "name": bad })))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {refused}");
    }
    let bind = |name: &str, route: &str| json!({ "input": { "name": name, "resource": resource, "environment": environment, "route": route } });
    // Not verified yet: nothing below it binds.
    let (status, refusal) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(bind(&tenant, "t1")),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verified', verified_at = now() WHERE name = $1",
    )
    .bind(&wildcard)
    .execute(pool)
    .await
    .unwrap();

    // A wildcard is bound to routes, not attached to projects.
    let (status, refusal) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.attach",
            Some(json!({ "input": { "name": wildcard, "projects": [slug] } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");

    // A host one label below binds without a domain of its own; two labels below does not.
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(bind(&tenant, "t1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let (status, refusal) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(bind(&deep, "t1")),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refusal}");

    // The wildcard itself binds, but waits for a certificate One holds.
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(bind(&wildcard, "web")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let before = routes(&mut alice, &resource).await;
    let route = |all: &Value, name: &str| {
        all.as_array()
            .unwrap()
            .iter()
            .find(|r| r["route"] == name)
            .unwrap_or_else(|| panic!("no route {name}: {all}"))
            .clone()
    };
    assert_eq!(route(&before, "t1")["bound"], json!([tenant]));
    let web_route = route(&before, "web");
    assert_eq!(web_route["bound"], json!([]), "{before}");
    assert_eq!(
        web_route["refused"][0]["host"],
        wildcard.as_str(),
        "{before}"
    );
    assert!(
        web_route["refused"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("certificate"),
        "{before}"
    );

    // The team uploads a certificate for the wildcard: the wildcard is served.
    let key = rcgen::KeyPair::generate().unwrap();
    let chain = rcgen::CertificateParams::new(vec![wildcard.clone()])
        .unwrap()
        .self_signed(&key)
        .unwrap()
        .pem();
    let (status, uploaded) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.certificate-upload",
            Some(json!({ "input": {
                "host": wildcard, "chain_pem": chain, "key_pem": key.serialize_pem()
            } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let after = routes(&mut alice, &resource).await;
    assert_eq!(route(&after, "web")["bound"], json!([wildcard]), "{after}");
    assert_eq!(route(&after, "web")["refused"], json!([]), "{after}");

    // A host below a verified wildcard takes a certificate of its own too.
    let key = rcgen::KeyPair::generate().unwrap();
    let chain = rcgen::CertificateParams::new(vec![tenant.clone()])
        .unwrap()
        .self_signed(&key)
        .unwrap()
        .pem();
    let (status, own) = alice
        .call(
            Method::POST,
            "/v1/actions/domains.certificate-upload",
            Some(json!({ "input": {
                "host": tenant, "chain_pem": chain, "key_pem": key.serialize_pem()
            } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{own}");
}

/// Spec 027 / H06 decision 9: an uploaded certificate warns 30, 14 and 7 days before
/// it ends and when it ends, once per threshold (`certificate.expiring`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploaded_certificates_warn_before_they_end() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let workspace = ever_one_core::WorkspaceId::new().to_string();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let host = format!("ends-{tag}.example.com");
    sqlx::query(
        "INSERT INTO p_domains.certificates
             (id, workspace_id, host, source, not_after, chain_pem, key_sealed)
         VALUES ($1, $2, $3, 'uploaded', now() + interval '10 days', 'chain', 'sealed')",
    )
    .bind(format!(
        "crt_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
    .bind(&workspace)
    .bind(&host)
    .execute(pool)
    .await
    .unwrap();
    let expiry = app.jobs.handler("domains.certificates-expiry").unwrap();
    let warned = || async {
        let days: Vec<i64> = sqlx::query_scalar(
            "SELECT (data->>'days')::BIGINT FROM one_outbox
              WHERE event_type = 'certificate.expiring' AND data->>'host' = $1 ORDER BY seq",
        )
        .bind(&host)
        .fetch_all(pool)
        .await
        .unwrap();
        days
    };
    // Ten days left: the 14-day warning, once.
    expiry.run(json!({})).await;
    expiry.run(json!({})).await;
    assert_eq!(warned().await, vec![14]);
    // Five days left: the 7-day one; ended: the last one.
    sqlx::query(
        "UPDATE p_domains.certificates SET not_after = now() + interval '5 days' WHERE host = $1",
    )
    .bind(&host)
    .execute(pool)
    .await
    .unwrap();
    expiry.run(json!({})).await;
    sqlx::query(
        "UPDATE p_domains.certificates SET not_after = now() - interval '1 hour' WHERE host = $1",
    )
    .bind(&host)
    .execute(pool)
    .await
    .unwrap();
    expiry.run(json!({})).await;
    expiry.run(json!({})).await;
    assert_eq!(warned().await, vec![14, 7, 0]);
    sqlx::query("DELETE FROM p_domains.certificates WHERE workspace_id = $1")
        .bind(&workspace)
        .execute(pool)
        .await
        .unwrap();
}

/// Spec 027 / H06 decision 16: kept certificates no host needs go. A host's
/// certificate stays while a route answers it (its generated host, a binding) or a node serves it,
/// and for 30 days after the last keep otherwise; one expired over a week ago goes either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_certificates_no_host_needs_are_dropped() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let workspace = ever_one_core::WorkspaceId::new().to_string();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let host = |what: &str| format!("{what}-{tag}.example.com");
    let keep = |name: String, kept_days_ago: i32, expires_in_days: i32| {
        let workspace = workspace.clone();
        async move {
            sqlx::query(
                "INSERT INTO p_domains.certificates
                     (id, workspace_id, host, source, not_after, chain_pem, key_sealed, updated_at)
                 VALUES ($1, $2, $3, 'node-acme', now() + make_interval(days => $4), 'chain',
                         'sealed', now() - make_interval(days => $5))",
            )
            .bind(format!(
                "crt_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            ))
            .bind(&workspace)
            .bind(&name)
            .bind(expires_in_days)
            .bind(kept_days_ago)
            .execute(pool)
            .await
            .unwrap();
        }
    };
    keep(host("gone"), 40, 50).await;
    keep(host("recent"), 1, 50).await;
    keep(host("generated"), 40, 50).await;
    keep(host("served"), 40, 50).await;
    keep(host("expired"), 1, -10).await;
    sqlx::query(
        "INSERT INTO p_domains.generated_hosts (host, owner, workspace_id, environment_id, resource_id)
         VALUES ($1, $2, $3, 'env_sweep', 'res_sweep')",
    )
    .bind(host("generated"))
    .bind(format!("sweep/{tag}"))
    .bind(&workspace)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO p_domains.served_hosts (target_id, workspace_id, workload, route, host)
         VALUES ($1, $2, 'prj/env/res', 'web', $3)",
    )
    .bind(format!("tgt_{tag}"))
    .bind(&workspace)
    .bind(host("served"))
    .execute(pool)
    .await
    .unwrap();

    app.jobs
        .handler("domains.certificates-sweep")
        .unwrap()
        .run(json!({}))
        .await;
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT host FROM p_domains.certificates WHERE workspace_id = $1 ORDER BY host",
    )
    .bind(&workspace)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        vec![host("generated"), host("recent"), host("served")],
        "the orphan and the expired one went"
    );
    for cleanup in [
        "DELETE FROM p_domains.certificates WHERE workspace_id = $1",
        "DELETE FROM p_domains.generated_hosts WHERE workspace_id = $1",
        "DELETE FROM p_domains.served_hosts WHERE workspace_id = $1",
    ] {
        sqlx::query(cleanup)
            .bind(&workspace)
            .execute(pool)
            .await
            .unwrap();
    }
}
