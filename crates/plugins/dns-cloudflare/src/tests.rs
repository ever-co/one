//! The provider against a stand-in of Cloudflare's API (no real API is ever called).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get};
use axum::{Json, Router};
use ever_one_dns_api::DnsError;
use ever_one_dns_api::RecordType;
use ever_one_dns_api::companion::{Companions, ZoneApi};
use ever_one_dns_api::zone::{DnsWriter, Record, Token, ZoneAccess};
use serde_json::{Value, json};

use super::Cloudflare;

#[derive(Default)]
struct Api {
    records: Vec<Value>,
    next: u32,
    posted: Vec<Value>,
    failing: bool,
}

type Shared = Arc<Mutex<Api>>;

fn authorised(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer good")
}

fn denied() -> (StatusCode, Json<Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "success": false, "errors": [{ "code": 9109, "message": "Unauthorized" }] })),
    )
}

async fn zones(
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return denied();
    }
    let result = if q.get("name").map(String::as_str) == Some("acme.com") {
        json!([{ "id": "z1", "name": "acme.com" }])
    } else {
        json!([])
    };
    (
        StatusCode::OK,
        Json(json!({ "success": true, "result": result })),
    )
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
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "success": false, "errors": [] })),
        );
    }
    let per: usize = q.get("per_page").and_then(|p| p.parse().ok()).unwrap_or(20);
    let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    let pages = api.records.len().div_ceil(per).max(1);
    let result: Vec<Value> = api
        .records
        .iter()
        .skip((page - 1) * per)
        .take(per)
        .cloned()
        .collect();
    (
        StatusCode::OK,
        Json(json!({ "success": true, "result": result,
                     "result_info": { "page": page, "total_pages": pages } })),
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
    if body["content"] == "refused" {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({ "success": false, "errors": [{ "code": 9005, "message": "Content for A record is invalid." }] }),
            ),
        );
    }
    let mut api = api.lock().unwrap();
    api.next += 1;
    let id = format!("r{}", api.next);
    let mut record = body.clone();
    record["id"] = json!(id);
    if body["type"] == "TXT" {
        // Cloudflare answers TXT content quoted.
        record["content"] = json!(format!("\"{}\"", body["content"].as_str().unwrap()));
    }
    api.records.push(record);
    api.posted.push(body);
    (
        StatusCode::OK,
        Json(json!({ "success": true, "result": { "id": id } })),
    )
}

async fn remove(
    State(api): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> (StatusCode, Json<Value>) {
    if !authorised(&headers) {
        return denied();
    }
    let mut api = api.lock().unwrap();
    let before = api.records.len();
    api.records.retain(|r| r["id"] != id.as_str());
    if api.records.len() == before {
        return (
            StatusCode::NOT_FOUND,
            Json(
                json!({ "success": false, "errors": [{ "code": 81044, "message": "Record does not exist." }] }),
            ),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "success": true, "result": { "id": id } })),
    )
}

async fn start() -> (Shared, Cloudflare) {
    let api: Shared = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://127.0.0.1:{}/client/v4",
        listener.local_addr().unwrap().port()
    );
    let router = Router::new()
        .route("/client/v4/zones", get(zones))
        .route("/client/v4/zones/z1/dns_records", get(list).post(create))
        .route("/client/v4/zones/z1/dns_records/{id}", delete(remove))
        .with_state(api.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (api, Cloudflare::new(&base).unwrap())
}

fn access(zone: &str, token: &str) -> ZoneAccess {
    ZoneAccess {
        zone: zone.into(),
        token: Token::new(token),
    }
}

#[tokio::test]
async fn only_a_token_that_reaches_the_zone_is_accepted() {
    let (_api, cf) = start().await;
    assert!(cf.check(&access("acme.com", "good")).await.is_ok());
    assert!(matches!(
        cf.check(&access("acme.com", "bad")).await,
        Err(DnsError::Denied(_))
    ));
    assert!(matches!(
        cf.check(&access("other.com", "good")).await,
        Err(DnsError::Denied(_))
    ));
}

#[tokio::test]
async fn records_are_written_unproxied_tagged_read_across_pages_and_removed() {
    let (api, cf) = start().await;
    {
        // Someone's records: more than a page of them, and a quoted TXT.
        let mut a = api.lock().unwrap();
        for i in 0..150 {
            a.records.push(json!({ "id": format!("f{i}"), "type": "A",
                                   "name": format!("h{i}.acme.com"), "content": "192.0.2.99" }));
        }
        a.records
            .push(json!({ "id": "spf", "type": "TXT", "name": "acme.com",
                               "content": "\"v=spf1 -all\"" }));
    }
    let w = Companions(cf);
    let zone = access("acme.com", "good");
    let wanted = Record {
        name: "shop.acme.com".into(),
        kind: RecordType::A,
        value: "203.0.113.10".into(),
        ttl: 300,
    };
    let reference = w.upsert_record(&zone, &wanted, "dnp_1-a").await.unwrap();
    assert_eq!(
        w.upsert_record(&zone, &wanted, "dnp_1-a").await.unwrap(),
        reference,
        "written once"
    );
    {
        let a = api.lock().unwrap();
        let record = a.posted.iter().find(|p| p["type"] == "A").unwrap();
        assert_eq!(record["proxied"], json!(false));
        let tag = a.posted.iter().find(|p| p["type"] == "TXT").unwrap();
        assert_eq!(tag["content"], "ever-managed=dnp_1-a");
        assert!(tag["name"].as_str().unwrap().starts_with("_ever-"));
        assert_eq!(a.posted.len(), 2);
    }
    let managed = w.list_managed(&zone).await.unwrap();
    assert_eq!(managed.len(), 1);
    assert_eq!(managed[0].managed.as_deref(), Some("dnp_1-a"));
    let apex = w.records(&zone, "acme.com").await.unwrap();
    assert_eq!(apex.len(), 1);
    assert_eq!(
        (apex[0].value.as_str(), apex[0].managed.is_none()),
        ("v=spf1 -all", true)
    );
    assert_eq!(
        w.records(&zone, "h149.acme.com").await.unwrap().len(),
        1,
        "the second page"
    );

    w.delete_record(&zone, &reference).await.unwrap();
    w.delete_record(&zone, &reference).await.unwrap();
    let a = api.lock().unwrap();
    assert_eq!(a.records.len(), 151, "only One's record and its tag went");
}

#[tokio::test]
async fn a_refused_record_is_invalid_and_an_outage_unavailable() {
    let (api, cf) = start().await;
    let zone = access("acme.com", "good");
    let refused = cf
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
    api.lock().unwrap().failing = true;
    assert!(matches!(
        cf.list(&zone).await,
        Err(DnsError::Unavailable(_))
    ));
}
