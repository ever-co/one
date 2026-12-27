//! Spec 027 / H06 decisions 14, 14a (A-H06-5, A-H06-16 first half): automatic DNS on the assembled
//! app, through `dns-fake`. A team connects a zone; One writes each domain's verification record
//! there and nothing else, a foreign record in the way waits for a confirmed (audited) replacement,
//! a removed domain's record goes, and disconnecting removes what One wrote. The foreign records of
//! the zone are the same at the end as at the start. The token is never shown and is kept sealed;
//! another team cannot see or sync the connection.
//!
//! Connecting, adding a domain and confirming each queue a sync, which a parallel test's worker
//! may run before this test's own: the counts a sync returns are asserted only where they cannot
//! depend on that (conflicts, and a sync with nothing left to do); the rest is asserted on the
//! zone and the records.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{Client, app, unique};

async fn act(client: &mut Client, action: &str, input: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/{action}"),
            Some(json!({ "input": input })),
        )
        .await
}

async fn sync(client: &mut Client, connection: &str) -> (StatusCode, Value) {
    act(
        client,
        "domains.dns-sync",
        json!({ "connection": connection }),
    )
    .await
}

async fn seed(client: &mut Client, name: &str, kind: &str, values: &[&str]) {
    let (status, body) = client
        .call(
            Method::PUT,
            "/v1/dns-fake/records",
            Some(json!({ "name": name, "type": kind, "values": values })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// What the fake zone holds under `zone`, sorted: `(name, type, value, managed)`.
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

fn foreign(all: &[(String, String, String, bool)]) -> Vec<(String, String, String, bool)> {
    all.iter().filter(|r| !r.3).cloned().collect()
}

async fn team(client: &mut Client, tag: &str) {
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Dns {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_dns_writes_only_its_own_records_and_waits_on_a_confirmed_replace() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let z = format!("z{tag}.example.com");
    let mut alice = app.sign_in(&unique("dns-alice")).await;
    team(&mut alice, &tag).await;

    // The zone already holds records someone else made.
    seed(&mut alice, &format!("www.{z}"), "A", &["198.51.100.7"]).await;
    seed(&mut alice, &z, "TXT", &["v=spf1 -all"]).await;
    seed(
        &mut alice,
        &format!("_ever-challenge.taken.{z}"),
        "A",
        &["198.51.100.8"],
    )
    .await;
    let before = foreign(&zone(&mut alice, &z).await);
    assert_eq!(before.len(), 3, "{before:?}");

    // A token the provider refuses connects nothing; a good one connects, never shown again.
    let token = format!("dns-token-{tag}");
    let (status, refused) = act(
        &mut alice,
        "domains.dns-connect",
        json!({ "provider": "fake", "zone": z, "token": "denied" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, connected) = act(
        &mut alice,
        "domains.dns-connect",
        json!({ "provider": "fake", "zone": z, "token": token }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{connected}");
    assert!(!connected.to_string().contains(&token));
    let connection = connected["id"].as_str().unwrap().to_owned();
    let sealed: String =
        sqlx::query_scalar("SELECT token_sealed FROM p_domains.dns_providers WHERE id = $1")
            .bind(&connection)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!sealed.contains(&token), "the token is sealed");
    let (status, again) = act(
        &mut alice,
        "domains.dns-connect",
        json!({ "provider": "fake", "zone": z, "token": token }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");

    // Two domains in the zone: a TXT proof that fits, and a CNAME proof a foreign A blocks.
    let shop = format!("shop.{z}");
    let blocked_name = format!("taken.{z}");
    for (name, method) in [(&shop, "dns-txt"), (&blocked_name, "dns-cname")] {
        let (status, d) = alice
            .call(
                Method::POST,
                "/v1/domains",
                Some(json!({ "name": name, "method": method })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{d}");
    }
    let (status, done) = sync(&mut alice, &connection).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["conflicts"], 1, "{done}");
    assert!(
        zone(&mut alice, &z)
            .await
            .iter()
            .any(|r| r.0 == format!("_ever-challenge.shop.{z}") && r.1 == "TXT" && r.3),
        "the proof is written, tagged"
    );

    // The written proof verifies the domain through the resolver.
    let (status, verified) = alice
        .call(Method::POST, &format!("/v1/domains/{shop}/verify"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{verified}");
    assert_eq!(verified["status"], "verified", "{verified}");

    // The blocked one waits, saying what is in the way; nothing foreign changed.
    let (status, records) = act(
        &mut alice,
        "domains.dns-records",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{records}");
    let blocked = records
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["state"] == "conflict")
        .unwrap_or_else(|| panic!("{records}"))
        .clone();
    assert_eq!(blocked["name"], format!("_ever-challenge.taken.{z}"));
    assert_eq!(blocked["foreign_value"], "A 198.51.100.8");
    assert_eq!(foreign(&zone(&mut alice, &z).await), before);
    // Syncing again changes nothing while nobody confirmed.
    let (_, done) = sync(&mut alice, &connection).await;
    assert_eq!(done["written"], 0, "{done}");
    assert_eq!(done["conflicts"], 1, "{done}");

    // Another team sees nothing of it.
    let mut bob = app.sign_in(&unique("dns-bob")).await;
    team(&mut bob, &format!("{tag}b")).await;
    let (status, _) = act(
        &mut bob,
        "domains.dns-records",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = act(
        &mut bob,
        "domains.dns-replace",
        json!({ "record": blocked["id"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A confirmed replacement is audited, then the next sync replaces the foreign record.
    let (status, confirmed) = act(
        &mut alice,
        "domains.dns-replace",
        json!({ "record": blocked["id"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(confirmed["replace_confirmed"], true);
    let (audited,): (Value,) = sqlx::query_as(
        "SELECT data FROM one_audit WHERE action = 'dns.replace-confirmed' AND target = $1",
    )
    .bind(format!("dns-record:{}", blocked["id"].as_str().unwrap()))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited["replaces"], "A 198.51.100.8");
    let (_, done) = sync(&mut alice, &connection).await;
    assert_eq!(done["conflicts"], 0, "{done}");
    let now = zone(&mut alice, &z).await;
    assert!(
        now.iter()
            .any(|r| r.0 == format!("_ever-challenge.taken.{z}") && r.1 == "CNAME" && r.3),
        "{now:?}"
    );
    let mut kept = before.clone();
    kept.retain(|r| r.0 != format!("_ever-challenge.taken.{z}"));
    assert_eq!(
        foreign(&now),
        kept,
        "only the confirmed record was replaced"
    );

    // A removed domain's proof goes; the rest stays.
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/domains/{shop}"), None)
        .await;
    assert!(status.is_success(), "{status}");
    let (status, done) = sync(&mut alice, &connection).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let now = zone(&mut alice, &z).await;
    assert!(
        !now.iter()
            .any(|r| r.0 == format!("_ever-challenge.shop.{z}")),
        "{now:?}"
    );
    assert_eq!(foreign(&now), kept);

    // Disconnecting removes what One wrote and leaves everything else.
    let (status, gone) = act(
        &mut alice,
        "domains.dns-disconnect",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["records_left"], 0, "{gone}");
    let end = zone(&mut alice, &z).await;
    assert!(end.iter().all(|r| !r.3), "{end:?}");
    assert_eq!(end, kept);
}
