//! The provider against a stand-in of DigitalOcean's domains API (no real API is ever called).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get};
use axum::{Json, Router};
use ever_one_dns_api::companion::{Companions, ZoneApi};
use ever_one_dns_api::zone::{DnsWriter, Record, Token, ZoneAccess};
use ever_one_dns_api::{DnsError, RecordType};
use serde_json::{Value, json};

use super::{DigitalOcean, absolute, relative};

#[derive(Default)]
struct Api {
    records: Vec<Value>,
    next: u64,
    posted: Vec<Value>,
    failing: bool,
}

type Shared = Arc<Mutex<Api>>;

fn authorised(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer good")
}

fn denied() -> (StatusCode, Json<Value>) {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "id": "unauthorized", "message": "Unable to authenticate you." })),
    )
}

async fn domain(headers: HeaderMap, Path(name): Path<String>) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return denied();
    }
    if name == "acme.com" {
        (StatusCode::OK, Json(json!({ "domain": { "name": name } })))
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "id": "not_found", "message": "The resource you requested could not be found." }),
            ),
        )
    }
}

async fn list(
    State(api): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return denied();
    }
    let api = api.lock().unwrap();
    if api.failing {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "id": "server_error", "message": "Server Error" })),
        );
    }
    let per: usize = q.get("per_page").and_then(|p| p.parse().ok()).unwrap_or(20);
    let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    let records: Vec<Value> = api
        .records
        .iter()
        .skip((page - 1) * per)
        .take(per)
        .cloned()
        .collect();
    let mut links = json!({});
    if page * per < api.records.len() {
        links = json!({ "pages": { "next": format!("https://api.digitalocean.com/v2/domains/acme.com/records?page={}", page + 1) } });
    }
    (
        StatusCode::OK,
        Json(json!({ "domain_records": records, "links": links,
                     "meta": { "total": api.records.len() } })),
    )
}

async fn create(
    State(api): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return denied();
    }
    if body["data"] == "refused" {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                json!({ "id": "unprocessable_entity", "message": "Data needs to be a valid IP address." }),
            ),
        );
    }
    let mut api = api.lock().unwrap();
    api.next += 1;
    let mut record = body.clone();
    record["id"] = json!(api.next);
    api.records.push(record.clone());
    api.posted.push(body);
    (
        StatusCode::CREATED,
        Json(json!({ "domain_record": record })),
    )
}

async fn remove(
    State(api): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return denied();
    }
    let mut api = api.lock().unwrap();
    let before = api.records.len();
    api.records.retain(|r| r["id"] != id);
    if api.records.len() == before {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "id": "not_found", "message": "The resource you requested could not be found." }),
            ),
        );
    }
    (StatusCode::NO_CONTENT, Json(Value::Null))
}

async fn start() -> (Shared, DigitalOcean) {
    let api: Shared = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://127.0.0.1:{}/v2",
        listener.local_addr().unwrap().port()
    );
    let router = Router::new()
        .route("/v2/domains/{name}", get(domain))
        .route("/v2/domains/acme.com/records", get(list).post(create))
        .route("/v2/domains/acme.com/records/{id}", delete(remove))
        .with_state(api.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (api, DigitalOcean::new(&base).unwrap())
}

fn access(zone: &str, token: &str) -> ZoneAccess {
    ZoneAccess {
        zone: zone.into(),
        token: Token::new(token),
    }
}

#[test]
fn names_are_relative_to_the_domain_on_the_wire() {
    assert_eq!(relative("acme.com", "acme.com"), "@");
    assert_eq!(relative("Shop.Acme.com", "acme.com"), "shop");
    assert_eq!(
        relative("_ever-1.shop.acme.com", "acme.com"),
        "_ever-1.shop"
    );
    assert_eq!(absolute("@", "acme.com"), "acme.com");
    assert_eq!(absolute("Shop", "acme.com"), "shop.acme.com");
}

#[tokio::test]
async fn only_a_token_that_reaches_the_domain_is_accepted() {
    let (_api, d) = start().await;
    assert!(d.check(&access("acme.com", "good")).await.is_ok());
    assert!(matches!(
        d.check(&access("acme.com", "bad")).await,
        Err(DnsError::Denied(_))
    ));
    assert!(matches!(
        d.check(&access("other.com", "good")).await,
        Err(DnsError::Denied(_))
    ));
}

#[tokio::test]
async fn records_are_written_tagged_read_across_pages_and_removed() {
    let (api, d) = start().await;
    {
        let mut a = api.lock().unwrap();
        for i in 0..250 {
            a.records.push(
                json!({ "id": 10_000 + i, "type": "A", "name": format!("h{i}"),
                                   "data": "192.0.2.99", "ttl": 1800 }),
            );
        }
        a.records
            .push(json!({ "id": 9, "type": "CNAME", "name": "www", "data": "@", "ttl": 1800 }));
    }
    let w = Companions(d);
    let zone = access("acme.com", "good");
    let wanted = Record {
        name: "_ever-challenge.shop.acme.com".into(),
        kind: RecordType::Cname,
        value: "abc.dcv.ever.internal".into(),
        ttl: 300,
    };
    let reference = w.upsert_record(&zone, &wanted, "dnp_1-c").await.unwrap();
    assert_eq!(
        w.upsert_record(&zone, &wanted, "dnp_1-c").await.unwrap(),
        reference
    );
    {
        let a = api.lock().unwrap();
        assert_eq!(a.posted.len(), 2, "a tag and the record, once");
        let record = a.posted.iter().find(|p| p["type"] == "CNAME").unwrap();
        assert_eq!(record["name"], "_ever-challenge.shop");
        assert_eq!(record["data"], "abc.dcv.ever.internal.");
    }
    let at = w
        .records(&zone, "_ever-challenge.shop.acme.com")
        .await
        .unwrap();
    assert_eq!(at.len(), 1);
    assert_eq!(
        (at[0].value.as_str(), at[0].managed.as_deref()),
        ("abc.dcv.ever.internal", Some("dnp_1-c"))
    );
    let www = w.records(&zone, "www.acme.com").await.unwrap();
    assert_eq!(
        (www[0].value.as_str(), www[0].managed.is_none()),
        ("acme.com", true)
    );
    assert_eq!(
        w.records(&zone, "h249.acme.com").await.unwrap().len(),
        1,
        "the second page"
    );

    w.delete_record(&zone, &reference).await.unwrap();
    w.delete_record(&zone, &reference).await.unwrap();
    assert_eq!(
        api.lock().unwrap().records.len(),
        251,
        "only One's record and its tag went"
    );
}

#[tokio::test]
async fn a_refused_record_is_invalid_and_an_outage_unavailable() {
    let (api, d) = start().await;
    let zone = access("acme.com", "good");
    let refused = d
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
        d.remove(&zone, "../x").await,
        Err(DnsError::Invalid(_))
    ));
    api.lock().unwrap().failing = true;
    assert!(matches!(d.list(&zone).await, Err(DnsError::Unavailable(_))));
}
