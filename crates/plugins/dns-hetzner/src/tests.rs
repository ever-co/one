//! The provider against a stand-in of the Hetzner Cloud API's zones (no real API is ever called).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_dns_api::companion::{Companions, ZoneApi};
use ever_one_dns_api::zone::{DnsWriter, Record, Token, ZoneAccess};
use ever_one_dns_api::{DnsError, RecordType};
use serde_json::{Value, json};

use super::{Hetzner, absolute, parse, plain, relative, wire};

/// Record sets by (relative name, type): TTL and values as held.
#[derive(Default)]
struct Api {
    sets: BTreeMap<(String, String), (u64, Vec<String>)>,
    failing: bool,
}

type Shared = Arc<Mutex<Api>>;

fn authorised(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer good")
}

fn error(status: StatusCode, code: &str, message: &str) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({ "error": { "code": code, "message": message } })),
    )
}

async fn zone(headers: HeaderMap, Path(zone): Path<String>) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "unable to authenticate",
        );
    }
    if zone == "acme.com" {
        (
            StatusCode::OK,
            Json(json!({ "zone": { "id": 7, "name": zone } })),
        )
    } else {
        error(StatusCode::NOT_FOUND, "not_found", "zone not found")
    }
}

async fn sets(
    State(api): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "unable to authenticate",
        );
    }
    let api = api.lock().unwrap();
    if api.failing {
        return error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "try again");
    }
    let per: usize = q.get("per_page").and_then(|p| p.parse().ok()).unwrap_or(25);
    let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    let all: Vec<Value> = api
        .sets
        .iter()
        .map(|((name, kind), (ttl, values))| {
            json!({ "id": format!("{name}/{kind}"), "name": name, "type": kind, "ttl": ttl,
                    "records": values.iter().map(|v| json!({ "value": v, "comment": null })).collect::<Vec<_>>() })
        })
        .collect();
    let next = (page * per < all.len()).then_some(page + 1);
    let rrsets: Vec<Value> = all.into_iter().skip((page - 1) * per).take(per).collect();
    (
        StatusCode::OK,
        Json(
            json!({ "rrsets": rrsets, "meta": { "pagination": { "page": page, "next_page": next } } }),
        ),
    )
}

async fn act(
    State(api): State<Shared>,
    headers: HeaderMap,
    Path((name, kind, action)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "unable to authenticate",
        );
    }
    let values: Vec<String> = body["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["value"].as_str().unwrap().to_owned())
        .collect();
    let mut api = api.lock().unwrap();
    let key = (name, kind);
    match action.as_str() {
        "add_records" => {
            if values.iter().any(|v| v == "refused") {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_input",
                    "invalid value",
                );
            }
            let ttl = body["ttl"].as_u64();
            if let (Some((held, _)), Some(ttl)) = (api.sets.get(&key), ttl)
                && *held != ttl
            {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_input",
                    "ttl does not match the record set",
                );
            }
            let set = api
                .sets
                .entry(key)
                .or_insert((ttl.unwrap_or(3600), Vec::new()));
            for v in values {
                if !set.1.contains(&v) {
                    set.1.push(v);
                }
            }
        }
        "remove_records" => {
            let Some(set) = api.sets.get_mut(&key) else {
                return error(StatusCode::NOT_FOUND, "not_found", "record set not found");
            };
            set.1.retain(|v| !values.contains(v));
            if set.1.is_empty() {
                api.sets.remove(&key);
            }
        }
        _ => return error(StatusCode::NOT_FOUND, "not_found", "no such action"),
    }
    (
        StatusCode::CREATED,
        Json(json!({ "action": { "id": 1, "status": "running" } })),
    )
}

async fn start() -> (Shared, Hetzner) {
    let api: Shared = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    let router = Router::new()
        .route("/v1/zones/{zone}", get(zone))
        .route("/v1/zones/acme.com/rrsets", get(sets))
        .route(
            "/v1/zones/acme.com/rrsets/{name}/{kind}/actions/{action}",
            post(act),
        )
        .with_state(api.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (api, Hetzner::new(&base).unwrap())
}

fn access(zone: &str, token: &str) -> ZoneAccess {
    ZoneAccess {
        zone: zone.into(),
        token: Token::new(token),
    }
}

#[test]
fn values_and_references_read_back_as_written() {
    assert_eq!(relative("acme.com", "acme.com"), "@");
    assert_eq!(absolute("_ever-1.www", "acme.com"), "_ever-1.www.acme.com");
    assert_eq!(wire(RecordType::Txt, "say \"hi\""), "\"say \\\"hi\\\"\"");
    assert_eq!(
        plain("TXT", &wire(RecordType::Txt, "say \"hi\"")),
        "say \"hi\""
    );
    assert_eq!(wire(RecordType::Cname, "a.example.net"), "a.example.net.");
    assert_eq!(plain("CNAME", "A.example.net."), "a.example.net");
    assert_eq!(parse("www/A|192.0.2.1"), Some(("www", "A", "192.0.2.1")));
    assert_eq!(parse("@/TXT|\"a|b\""), Some(("@", "TXT", "\"a|b\"")));
    assert_eq!(parse("www|192.0.2.1"), None);
    assert_eq!(parse("www/MX|10 mail"), None);
}

#[tokio::test]
async fn only_a_token_that_reaches_the_zone_is_accepted() {
    let (_api, h) = start().await;
    assert!(h.check(&access("acme.com", "good")).await.is_ok());
    assert!(matches!(
        h.check(&access("acme.com", "bad")).await,
        Err(DnsError::Denied(_))
    ));
    assert!(matches!(
        h.check(&access("other.com", "good")).await,
        Err(DnsError::Denied(_))
    ));
}

#[tokio::test]
async fn values_join_and_leave_record_sets_without_touching_the_rest() {
    let (api, h) = start().await;
    {
        let mut a = api.lock().unwrap();
        a.sets.insert(
            ("@".into(), "TXT".into()),
            (3600, vec!["\"v=spf1 -all\"".into()]),
        );
        for i in 0..120 {
            a.sets.insert(
                (format!("h{i:03}"), "A".into()),
                (3600, vec!["192.0.2.99".into()]),
            );
        }
    }
    let w = Companions(h);
    let zone = access("acme.com", "good");
    let wanted = Record {
        name: "acme.com".into(),
        kind: RecordType::Txt,
        value: "ever-verify=abc".into(),
        ttl: 300,
    };
    let reference = w.upsert_record(&zone, &wanted, "dnp_1-t").await.unwrap();
    assert_eq!(
        w.upsert_record(&zone, &wanted, "dnp_1-t").await.unwrap(),
        reference
    );
    {
        let a = api.lock().unwrap();
        let apex = &a.sets[&("@".to_owned(), "TXT".to_owned())];
        assert_eq!(apex.0, 3600, "the set keeps its TTL");
        assert_eq!(
            apex.1,
            vec![
                "\"v=spf1 -all\"".to_owned(),
                "\"ever-verify=abc\"".to_owned()
            ]
        );
        let tag = a
            .sets
            .iter()
            .find(|((n, _), _)| n.starts_with("_ever-"))
            .unwrap();
        assert_eq!(
            (tag.1.0, tag.1.1[0].as_str()),
            (300, "\"ever-managed=dnp_1-t\"")
        );
    }
    let at = w.records(&zone, "acme.com").await.unwrap();
    assert_eq!(at.len(), 2);
    assert!(
        at.iter()
            .any(|r| r.value == "v=spf1 -all" && r.managed.is_none())
    );
    assert!(
        at.iter()
            .any(|r| r.value == "ever-verify=abc" && r.managed.as_deref() == Some("dnp_1-t"))
    );
    assert_eq!(
        w.records(&zone, "h119.acme.com").await.unwrap().len(),
        1,
        "the second page"
    );

    w.delete_record(&zone, &reference).await.unwrap();
    w.delete_record(&zone, &reference).await.unwrap();
    let a = api.lock().unwrap();
    assert_eq!(
        a.sets.len(),
        121,
        "the companion's set is gone, the rest stays"
    );
    assert_eq!(
        a.sets[&("@".to_owned(), "TXT".to_owned())].1,
        vec!["\"v=spf1 -all\"".to_owned()]
    );
}

#[tokio::test]
async fn a_refused_record_is_invalid_and_an_outage_unavailable() {
    let (api, h) = start().await;
    let zone = access("acme.com", "good");
    let refused = h
        .add(
            &zone,
            &Record {
                name: "shop.acme.com".into(),
                kind: RecordType::A,
                value: "refused".into(),
                ttl: 300,
            },
        )
        .await;
    assert!(matches!(refused, Err(DnsError::Invalid(_))), "{refused:?}");
    assert!(matches!(
        h.remove(&zone, "garbage").await,
        Err(DnsError::Invalid(_))
    ));
    api.lock().unwrap().failing = true;
    assert!(matches!(h.list(&zone).await, Err(DnsError::Unavailable(_))));
}
