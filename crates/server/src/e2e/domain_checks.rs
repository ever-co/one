//! Spec 083 / H62: the domain a deploy names, checked before anything is made (`domain.verifiable`,
//! owned by `domains`), and a bind sent again. The check never says whether another workspace holds
//! or binds the host (A-H06-4); a bind sent again answers the binding it made, after the same
//! checks as the first, and writes nothing twice.

use axum::http::{Method, StatusCode};
use ever_one_core::{Principal, SessionId, WorkspaceId};
use ever_one_preflight_api::{
    DomainWant, Finding, Level, Next, PreflightChecks, PreflightInput, has_blocker,
};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

/// A signed-in owner of a fresh team named `name`, the team's id, and the owner as a check sees
/// them (the session is not consulted by the authoriser).
async fn team(app: &App, tag: &str, name: &str) -> (Client, WorkspaceId, Principal) {
    let mut client = app.sign_in(&unique(tag)).await;
    let (status, team) = client
        .call(Method::POST, "/v1/teams", Some(json!({ "name": name })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws = team["id"].as_str().unwrap().parse().unwrap();
    let (_, me) = client.call(Method::GET, "/v1/auth/me", None).await;
    let principal = Principal::Account {
        account: me["account"]["id"].as_str().unwrap().parse().unwrap(),
        session: SessionId::new(),
    };
    (client, ws, principal)
}

/// An app resource with the routes `web` and `api`, in a new project: its id and environment.
async fn resource(client: &mut Client, project: &str) -> (String, String) {
    let (status, created) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": project, "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, web) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": created["slug"], "environment": "production", "kind": "app",
                "name": "web",
                "spec": {
                    "image": "registry.example.com/acme/shop:1",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [
                        { "name": "web", "process": "web", "port": "http" },
                        { "name": "api", "process": "web", "port": "http", "path": "/api" }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    (
        web["id"].as_str().unwrap().to_owned(),
        web["environment_id"].as_str().unwrap().to_owned(),
    )
}

/// Adds `name` to the client's team, not verified.
async fn add(client: &mut Client, name: &str) {
    let (status, added) = client
        .call(Method::POST, "/v1/domains", Some(json!({ "name": name })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
}

/// Marks `name` of `ws` verified, as a passing DNS check leaves it.
async fn verify(app: &App, ws: WorkspaceId, name: &str) {
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verified', verified_at = now()
          WHERE workspace_id = $1 AND name = $2",
    )
    .bind(ws.to_string())
    .bind(name)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// `domains.bind` of `host` to `route` of `resource`.
async fn bind(
    client: &mut Client,
    host: &str,
    resource: &str,
    environment: &str,
    route: &str,
) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(json!({ "input": { "name": host, "resource": resource,
                                    "environment": environment, "route": route } })),
        )
        .await
}

/// What `domain.verifiable` says of `host` for `principal` in `ws`.
async fn checked(
    checks: &PreflightChecks,
    ws: WorkspaceId,
    principal: &Principal,
    host: Option<&str>,
) -> Vec<Finding> {
    let mut input = PreflightInput::new(ws, principal.clone());
    input.domain = Some(DomainWant {
        host: host.map(str::to_owned),
    });
    checks
        .run(&input)
        .await
        .into_iter()
        .filter(|f| f.check == "domain.verifiable")
        .collect()
}

fn codes(found: &[Finding]) -> Vec<(&str, Level, Option<Next>)> {
    found
        .iter()
        .map(|f| (f.code.as_str(), f.level, f.next))
        .collect()
}

/// Sets where `name` of `ws` pointed at its last check, and its TLS mode.
async fn point(app: &App, ws: WorkspaceId, name: &str, state: Option<&str>, upstream: bool) {
    let trusted: Vec<String> = if upstream {
        vec!["192.0.2.0/24".to_owned()]
    } else {
        Vec::new()
    };
    sqlx::query(
        "UPDATE p_domains.domains SET pointing = $3, tls_mode = $4, trusted = $5
          WHERE workspace_id = $1 AND name = $2",
    )
    .bind(ws.to_string())
    .bind(name)
    .bind(state.map(|s| json!({ "state": s, "addresses": ["192.0.2.10"], "hint": "a hint" })))
    .bind(if upstream {
        "upstream-terminated"
    } else {
        "acme"
    })
    .bind(&trusted)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// Spec 083 plan §3 (`domain.verifiable`): a host the workspace does not hold is said with one text
/// whether it was never added here or added and not verified, whoever else holds or binds it, so it
/// never says that another workspace does; a held host another route answers is said naming nobody;
/// both warn, and never stop the plan, until the deploy flow binds the domain itself; where the
/// name points is a warning; a generated host, or a person without `domains:read`, gets nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deploys_own_domain_is_checked_before_anything_is_made() {
    let Some(app) = app().await else { return };
    let checks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<PreflightChecks>()
        .unwrap();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, a, alice_p) = team(&app, "dom-check-a", &format!("Domain check A {tag}")).await;
    let b_name = format!("Domain check B {tag}");
    let (mut bob, b, _) = team(&app, "dom-check-b", &b_name).await;
    let host = format!("app.x-{tag}.example.com");
    let wildcard = format!("*.x-{tag}.example.com");

    // A generated host, or nobody who may read domains: nothing to say.
    assert_eq!(
        checked(&checks, a, &alice_p, None).await,
        [] as [ever_one_preflight_api::Finding; 0]
    );
    assert_eq!(
        checked(&checks, a, &Principal::Anonymous, Some(&host)).await,
        [] as [ever_one_preflight_api::Finding; 0]
    );

    // Not added here, and nobody holds it: one warning, which does not stop the plan.
    let not_added = checked(&checks, a, &alice_p, Some(&host)).await;
    assert_eq!(
        codes(&not_added),
        [(
            "domain.unverified",
            Level::Warning,
            Some(Next::VerifyDomain)
        )]
    );
    assert_eq!(not_added[0].subject, "domain");
    assert!(!has_blocker(&not_added));

    // Another workspace holds the host through its verified wildcard and binds it.
    add(&mut bob, &wildcard).await;
    verify(&app, b, &wildcard).await;
    let (b_resource, b_environment) = resource(&mut bob, &format!("b-{tag}")).await;
    let (status, b_binding) = bind(&mut bob, &host, &b_resource, &b_environment, "web").await;
    assert_eq!(status, StatusCode::OK, "{b_binding}");
    let b_binding = b_binding["id"].as_str().unwrap().to_owned();
    let of_b = [
        b.to_string(),
        b_name.clone(),
        b_resource.clone(),
        b_environment.clone(),
        b_binding.clone(),
    ];
    // Every text A is given below goes through this one assertion (proven able to fail: PR A's
    // body).
    let names_nothing_of_b = |said: &str| {
        for part in &of_b {
            assert!(!said.contains(part.as_str()), "{part}: {said}");
        }
    };
    // A has added nothing, B holds and binds the host: A is told what it would be told were the
    // host nobody's.
    let nothing_here = checked(&checks, a, &alice_p, Some(&host)).await;
    names_nothing_of_b(&serde_json::to_string(&nothing_here).unwrap());
    assert_eq!(nothing_here, not_added, "the same whoever else holds it");
    // Added here and not verified: the same words again.
    add(&mut alice, &host).await;
    let unverified = checked(&checks, a, &alice_p, Some(&host)).await;
    names_nothing_of_b(&serde_json::to_string(&unverified).unwrap());
    assert_eq!(unverified, not_added, "the same, added or not");

    // Verified here, but the host answers the other workspace's route: said naming nobody.
    verify(&app, a, &host).await;
    let bound = checked(&checks, a, &alice_p, Some(&host)).await;
    names_nothing_of_b(&serde_json::to_string(&bound).unwrap());
    assert_eq!(
        codes(&bound),
        [("domain.bound_elsewhere", Level::Warning, None)]
    );
    assert!(!has_blocker(&bound));
    // So is a bind of it here (A-H06-4): coded, no id.
    let (a_resource, a_environment) = resource(&mut alice, &format!("a-{tag}")).await;
    let (status, refused) = bind(&mut alice, &host, &a_resource, &a_environment, "web").await;
    let said = refused.to_string();
    names_nothing_of_b(&said);
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert!(said.contains("host-bound:"), "{said}");

    // Free once the other workspace unbinds it; not checked yet, nothing to say.
    let (status, unbound) = bob
        .call(
            Method::POST,
            "/v1/actions/domains.unbind",
            Some(json!({ "input": { "binding": b_binding } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{unbound}");
    assert_eq!(
        checked(&checks, a, &alice_p, Some(&host)).await,
        [] as [ever_one_preflight_api::Finding; 0]
    );

    // Where the name pointed at its last check: a warning each, never its addresses.
    for (state, code) in [
        ("none", "dns.missing"),
        ("elsewhere", "dns.elsewhere"),
        ("proxied", "dns.proxied"),
    ] {
        point(&app, a, &host, Some(state), false).await;
        let found = checked(&checks, a, &alice_p, Some(&host)).await;
        assert_eq!(
            codes(&found),
            [(code, Level::Warning, Some(Next::VerifyDomain))],
            "{state}"
        );
        let said = serde_json::to_string(&found).unwrap();
        assert!(
            !said.contains("192.0.2.10") && !said.contains("a hint"),
            "{said}"
        );
    }
    // Behind the proxy by choice, or served: nothing to say.
    point(&app, a, &host, Some("proxied"), true).await;
    assert_eq!(
        checked(&checks, a, &alice_p, Some(&host)).await,
        [] as [ever_one_preflight_api::Finding; 0]
    );
    point(&app, a, &host, Some("served"), false).await;
    assert_eq!(
        checked(&checks, a, &alice_p, Some(&host)).await,
        [] as [ever_one_preflight_api::Finding; 0]
    );
}

/// What a bind wrote, counted: the workspace's audit rows, the events that name the host and the
/// edge refreshes queued for the resource. `domains.bind` writes no audit row and no event today,
/// not even the first time, so the first two counts are guards only: the live count is the
/// refreshes.
async fn written(app: &App, ws: WorkspaceId, host: &str, resource: &str) -> (i64, i64, i64) {
    let pool = app.inspect();
    let one = |sql: &'static str, arg: String| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .bind(arg)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    (
        one(
            "SELECT count(*) FROM one_audit WHERE workspace_id = $1",
            ws.to_string(),
        )
        .await,
        one(
            "SELECT count(*) FROM one_outbox WHERE data::text LIKE '%' || $1 || '%'",
            host.to_owned(),
        )
        .await,
        one(
            "SELECT count(*) FROM one_job
              WHERE kind = 'domains.edge-refresh' AND payload->>'resource' = $1",
            resource.to_owned(),
        )
        .await,
    )
}

/// Spec 083 (a deploy flow's step run again): a bind sent again answers the binding it made, with
/// the same status and shape, and writes nothing twice; it runs the same checks as the first (a
/// member without `domains:write` is refused, a domain no longer verified is refused, another
/// workspace's identical request is never its replay). The same host on another route is the coded
/// conflict, naming nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bind_sent_again_answers_its_binding() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, a, _) = team(&app, "dom-bind-a", &format!("Domain bind A {tag}")).await;
    let (mut bob, _, _) = team(&app, "dom-bind-b", &format!("Domain bind B {tag}")).await;
    let host = format!("shop-{tag}.example.com");
    let (resource, environment) = resource(&mut alice, &format!("shop-{tag}")).await;
    add(&mut alice, &host).await;
    verify(&app, a, &host).await;
    // A viewer of the team (no `domains:write`), joined before the counts below are taken.
    let mut carol = super::join(&app, &mut alice, &unique("dom-bind-c"), "viewer").await;

    let (status, first) = bind(&mut alice, &host, &resource, &environment, "web").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let id = first["id"].as_str().unwrap().to_owned();
    let before = written(&app, a, &host, &resource).await;
    // The live count: the first bind queued one refresh of the edge, and the replay none (the
    // audit and event counts are guards, see `written`).
    assert_eq!(before.2, 1, "the first bind queued one refresh of the edge");
    let (status, again) = bind(&mut alice, &host, &resource, &environment, "web").await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, first, "the binding it made, as it was answered");
    assert_eq!(
        written(&app, a, &host, &resource).await,
        before,
        "nothing written twice"
    );

    // A member who may not bind (`domains:write`) is refused before any replay: never the binding.
    let (status, denied) = bind(&mut carol, &host, &resource, &environment, "web").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert!(!denied.to_string().contains(&id), "{denied}");
    assert_eq!(written(&app, a, &host, &resource).await, before);

    // The same host on another route of the resource: the coded conflict, no id.
    let (status, refused) = bind(&mut alice, &host, &resource, &environment, "api").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let said = refused.to_string();
    assert!(said.contains("host-bound:"), "{said}");
    assert!(!said.contains(&id) && !said.contains(&resource), "{said}");

    // Another workspace's identical request is checked as its own: never this binding.
    let (status, theirs) = bind(&mut bob, &host, &resource, &environment, "web").await;
    assert_ne!(status, StatusCode::OK, "{theirs}");
    assert!(!theirs.to_string().contains(&id), "{theirs}");

    // A domain no longer verified is refused, as a first bind would be: a replay skips nothing.
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'pending' WHERE workspace_id = $1 AND name = $2",
    )
    .bind(a.to_string())
    .bind(&host)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, unverified) = bind(&mut alice, &host, &resource, &environment, "web").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{unverified}");
    assert_eq!(written(&app, a, &host, &resource).await, before);
}
