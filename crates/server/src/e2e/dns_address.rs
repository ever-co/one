//! Spec 027 / H06 decision 12a (address records; A-H06-15 records half): the hosts a node serves
//! get `A`/`AAAA` records at its public addresses in a connected zone, `AAAA` only for an IPv6-only
//! node; a foreign `A` in the way waits (the `AAAA` beside it does not); a workload that no longer
//! serves a host takes its records with it; foreign records never change. What a node serves is
//! recorded by the `node` adapter after `edge.apply` (`EdgeNames::serving`), called directly here.
//!
//! A node without public ingress serves through One's relay (decision 17): its host
//! gets a `CNAME` to the relay's name instead.
//!
//! The installation's own zone is configured in the settings, not by a team: every workspace's
//! hosts served there get their records, and no team sees or syncs that zone.

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_edge_api::{EdgeNames, RouteOwner, Serving};
use serde_json::{Value, json};

use super::{Client, app, app_with, unique};

async fn act(client: &mut Client, action: &str, input: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/{action}"),
            Some(json!({ "input": input })),
        )
        .await
}

/// The fake zone under `zone`, sorted: `(name, type, value, managed)`.
async fn zone(client: &mut Client, zone: &str) -> Vec<(String, String, String, bool)> {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/dns-fake/records?under={zone}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut all: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_owned(),
                r["type"].as_str().unwrap().to_owned(),
                r["value"].as_str().unwrap().to_owned(),
                !r["managed"].is_null(),
            )
        })
        .collect();
    all.sort();
    all
}

fn managed(all: &[(String, String, String, bool)]) -> Vec<(String, String, String)> {
    all.iter()
        .filter(|r| r.3)
        .map(|r| (r.0.clone(), r.1.clone(), r.2.clone()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn served_hosts_get_address_records_and_lose_them_when_no_longer_served() {
    let Some(app) = app().await else { return };
    let resources = app.assembled.composition.host.resources();
    let names = resources.get::<EdgeNames>().unwrap().clone();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let z = format!("a{tag}.example.com");
    let mut alice = app.sign_in(&unique("dnsaddr")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Addr {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");

    // Someone's old server still answers `old.<zone>`.
    let (status, _) = alice
        .call(
            Method::PUT,
            "/v1/dns-fake/records",
            Some(json!({ "name": format!("old.{z}"), "type": "A", "values": ["192.0.2.1"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let foreign = zone(&mut alice, &z).await;

    let (status, connected) = act(
        &mut alice,
        "domains.dns-connect",
        json!({ "provider": "fake", "zone": z, "token": format!("t-{tag}") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{connected}");
    let connection = connected["id"].as_str().unwrap().to_owned();
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_domains.dns_providers WHERE id = $1")
            .bind(&connection)
            .fetch_one(app.inspect())
            .await
            .unwrap();

    let owner = RouteOwner {
        workspace: workspace.parse().unwrap(),
        project: format!("prj_{tag}"),
        environment: "production".into(),
        resource: "web".into(),
        instance: None,
        route: String::new(),
    };
    let serve = |target: &str, v4: &[&str], v6: &[&str], hosts: &[String]| Serving {
        workload: owner.clone(),
        target: target.into(),
        v4: v4.iter().map(|s| (*s).to_owned()).collect(),
        v6: v6.iter().map(|s| (*s).to_owned()).collect(),
        relay: None,
        routes: vec![("http".into(), hosts.to_vec())],
    };
    // A home lab without public ingress, which serves through the relay.
    let relayed = |hosts: &[String]| Serving {
        workload: owner.clone(),
        target: format!("tgt_c{tag}"),
        v4: Vec::new(),
        v6: Vec::new(),
        relay: Some("Relay.Example.TEST".into()),
        routes: vec![("http".into(), hosts.to_vec())],
    };
    let (shop, old, six) = (format!("shop.{z}"), format!("old.{z}"), format!("six.{z}"));
    let home = format!("home.{z}");
    // A dual-stack node serves two hosts; an IPv6-only node serves a third.
    names
        .serving(&serve(
            &format!("tgt_a{tag}"),
            &["203.0.113.10"],
            &["2001:db8::10"],
            &[shop.clone(), old.clone()],
        ))
        .await
        .unwrap();
    names
        .serving(&serve(
            &format!("tgt_b{tag}"),
            &[],
            &["2001:db8::20"],
            std::slice::from_ref(&six),
        ))
        .await
        .unwrap();
    names
        .serving(&relayed(std::slice::from_ref(&home)))
        .await
        .unwrap();

    let (status, done) = act(
        &mut alice,
        "domains.dns-sync",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(
        done["conflicts"], 1,
        "only the A behind the foreign A waits: {done}"
    );
    let now = zone(&mut alice, &z).await;
    assert_eq!(
        managed(&now),
        vec![
            (home.clone(), "CNAME".into(), "relay.example.test".into()),
            (old.clone(), "AAAA".into(), "2001:db8::10".into()),
            (shop.clone(), "A".into(), "203.0.113.10".into()),
            (shop.clone(), "AAAA".into(), "2001:db8::10".into()),
            (six.clone(), "AAAA".into(), "2001:db8::20".into()),
        ],
        "{now:?}"
    );
    let still: Vec<_> = now.iter().filter(|r| !r.3).cloned().collect();
    assert_eq!(still, foreign);

    // The workloads stop serving: their records go, the waiting one is forgotten, and the
    // foreign record stays.
    names
        .serving(&serve(
            &format!("tgt_a{tag}"),
            &["203.0.113.10"],
            &["2001:db8::10"],
            &[],
        ))
        .await
        .unwrap();
    names
        .serving(&serve(&format!("tgt_b{tag}"), &[], &["2001:db8::20"], &[]))
        .await
        .unwrap();
    names.serving(&relayed(&[])).await.unwrap();
    let (_, done) = act(
        &mut alice,
        "domains.dns-sync",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(done["conflicts"], 0, "{done}");
    let (_, records) = act(
        &mut alice,
        "domains.dns-records",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(records, json!([]), "{records}");
    assert_eq!(zone(&mut alice, &z).await, foreign);

    let (status, gone) = act(
        &mut alice,
        "domains.dns-disconnect",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_hosts_get_records_in_the_installations_zone() {
    // The zone's token comes from a variable the settings name; CI sets this one.
    const TOKEN_ENV: &str = "ONE_E2E_HOSTING_URL_KEY";
    if std::env::var(TOKEN_ENV).map_or(true, |k| k.trim().is_empty()) {
        assert!(std::env::var_os("CI").is_none(), "CI sets {TOKEN_ENV}");
        eprintln!("{TOKEN_ENV} not set; skipping");
        return;
    }
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let iz = format!("i{tag}.example.net");
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "domains": { "installation_dns": [
            { "provider": "fake", "zone": iz, "token_env": TOKEN_ENV }
        ] } }),
    )
    .await
    else {
        return;
    };
    let names = app
        .assembled
        .composition
        .host
        .resources()
        .get::<EdgeNames>()
        .unwrap()
        .clone();
    let sync = app.jobs.handler("domains.dns-sync").unwrap();
    let mut alice = app.sign_in(&unique("dnsinst")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Inst {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let id: String = sqlx::query_scalar(
        "SELECT id FROM p_domains.dns_providers WHERE zone = $1 AND workspace_id IS NULL",
    )
    .bind(&iz)
    .fetch_one(app.inspect())
    .await
    .expect("the settings' zone is a connection from the start");

    let (web, api, taken) = (
        format!("web-a.{iz}"),
        format!("api-b.{iz}"),
        format!("taken.{iz}"),
    );
    // The operator's own records: one unrelated, one where a generated host would go.
    for (name, value) in [
        (format!("www.{iz}"), "192.0.2.7"),
        (taken.clone(), "192.0.2.8"),
    ] {
        let (status, _) = alice
            .call(
                Method::PUT,
                "/v1/dns-fake/records",
                Some(json!({ "name": name, "type": "A", "values": [value] })),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let foreign = zone(&mut alice, &iz).await;

    // Two workspaces' workloads: a dual-stack node and an IPv6-only one.
    let serve =
        |workspace: WorkspaceId, target: &str, v4: &[&str], v6: &[&str], hosts: &[&str]| Serving {
            workload: RouteOwner {
                workspace,
                project: format!("prj_{tag}"),
                environment: "production".into(),
                resource: "web".into(),
                instance: None,
                route: String::new(),
            },
            target: target.into(),
            v4: v4.iter().map(|s| (*s).to_owned()).collect(),
            v6: v6.iter().map(|s| (*s).to_owned()).collect(),
            relay: None,
            routes: vec![(
                "http".into(),
                hosts.iter().map(|s| (*s).to_owned()).collect(),
            )],
        };
    let (a, b) = (WorkspaceId::new(), WorkspaceId::new());
    let (node_a, node_b) = (format!("tgt_ia{tag}"), format!("tgt_ib{tag}"));
    names
        .serving(&serve(
            a,
            &node_a,
            &["203.0.113.30"],
            &["2001:db8::30"],
            &[web.as_str(), taken.as_str(), "shop.example.org"],
        ))
        .await
        .unwrap();
    names
        .serving(&serve(b, &node_b, &[], &["2001:db8::40"], &[api.as_str()]))
        .await
        .unwrap();

    sync.run(json!({ "connection": id })).await;
    let now = zone(&mut alice, &iz).await;
    assert_eq!(
        managed(&now),
        vec![
            (api.clone(), "AAAA".into(), "2001:db8::40".into()),
            (taken.clone(), "AAAA".into(), "2001:db8::30".into()),
            (web.clone(), "A".into(), "203.0.113.30".into()),
            (web.clone(), "AAAA".into(), "2001:db8::30".into()),
        ],
        "{now:?}"
    );
    let still: Vec<_> = now.iter().filter(|r| !r.3).cloned().collect();
    assert_eq!(still, foreign, "the operator's records never change");
    let waiting: (String, Option<String>) = sqlx::query_as(
        "SELECT state, foreign_value FROM p_domains.managed_records
          WHERE dns_provider_id = $1 AND name = $2 AND type = 'A'",
    )
    .bind(&id)
    .bind(&taken)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(waiting, ("conflict".into(), Some("A 192.0.2.8".into())));
    let teams: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_domains.managed_records
          WHERE dns_provider_id = $1 AND workspace_id IS NOT NULL",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(teams, 0, "the installation's records belong to no team");

    // No team sees or syncs the installation's zone.
    let (status, listed) = act(&mut alice, "domains.dns-providers", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(!listed.to_string().contains(&iz), "{listed}");
    for action in [
        "domains.dns-records",
        "domains.dns-sync",
        "domains.dns-disconnect",
    ] {
        let (status, body) = act(&mut alice, action, json!({ "connection": id })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {body}");
    }

    // The workloads stop serving: their records go; the operator's stay.
    names
        .serving(&serve(
            a,
            &node_a,
            &["203.0.113.30"],
            &["2001:db8::30"],
            &[],
        ))
        .await
        .unwrap();
    names
        .serving(&serve(b, &node_b, &[], &["2001:db8::40"], &[]))
        .await
        .unwrap();
    sync.run(json!({ "connection": id })).await;
    assert_eq!(zone(&mut alice, &iz).await, foreign);

    sqlx::query("DELETE FROM p_domains.dns_providers WHERE id = $1")
        .bind(&id)
        .execute(app.inspect())
        .await
        .unwrap();
}
