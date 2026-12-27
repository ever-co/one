//! The provider against a stand-in of Route 53's API (no real API is ever called).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use ever_one_dns_api::companion::{Companions, ZoneApi};
use ever_one_dns_api::zone::{DnsWriter, Record, Token, ZoneAccess};
use ever_one_dns_api::{DnsError, RecordType};

use super::{Route53, name_of, parse, plain, wire, xml};

/// A record set as held: TTL, values, alias target.
type Held = (u32, Vec<String>, Option<String>);

/// Record sets by (name with its dot, type).
#[derive(Default)]
struct Api {
    sets: BTreeMap<(String, String), Held>,
    changes: Vec<String>,
}

type Shared = Arc<Mutex<Api>>;

fn signed(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| {
            a.starts_with("AWS4-HMAC-SHA256 Credential=AKIDGOOD/")
                && a.contains("/us-east-1/route53/aws4_request")
        })
        && headers.contains_key("x-amz-date")
}

fn error(status: StatusCode, code: &str) -> (StatusCode, String) {
    (
        status,
        format!(
            "<ErrorResponse><Error><Type>Sender</Type><Code>{code}</Code>\
             <Message>{code}</Message></Error></ErrorResponse>"
        ),
    )
}

async fn zones(
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, String) {
    if !signed(&headers) {
        return error(StatusCode::FORBIDDEN, "InvalidClientTokenId");
    }
    // Zones from `dnsname` on, in order: the next one is someone else's.
    let zone = if q["dnsname"].as_str() <= "acme.com" {
        "acme.com."
    } else {
        "zzz.com."
    };
    (
        StatusCode::OK,
        format!(
            "<ListHostedZonesByNameResponse><HostedZones><HostedZone><Id>/hostedzone/Z1</Id>\
             <Name>{zone}</Name><Config><PrivateZone>false</PrivateZone></Config></HostedZone>\
             </HostedZones><IsTruncated>false</IsTruncated></ListHostedZonesByNameResponse>"
        ),
    )
}

fn shown(name: &str, kind: &str, set: &Held) -> String {
    let body = if let Some(alias) = &set.2 {
        format!(
            "<AliasTarget><HostedZoneId>Z2</HostedZoneId><DNSName>{alias}</DNSName><EvaluateTargetHealth>false</EvaluateTargetHealth></AliasTarget>"
        )
    } else {
        let mut values = String::new();
        for v in &set.1 {
            values.push_str("<ResourceRecord><Value>");
            values.push_str(&xml::escape(v));
            values.push_str("</Value></ResourceRecord>");
        }
        format!(
            "<TTL>{}</TTL><ResourceRecords>{values}</ResourceRecords>",
            set.0
        )
    };
    format!("<ResourceRecordSet><Name>{name}</Name><Type>{kind}</Type>{body}</ResourceRecordSet>")
}

async fn rrsets(
    State(api): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, String) {
    if !signed(&headers) {
        return error(StatusCode::FORBIDDEN, "InvalidClientTokenId");
    }
    let api = api.lock().unwrap();
    let max: usize = q
        .get("maxitems")
        .and_then(|m| m.parse().ok())
        .unwrap_or(100);
    let start = (
        q.get("name").cloned().unwrap_or_default(),
        q.get("type").cloned().unwrap_or_default(),
    );
    let from: Vec<_> = api.sets.iter().filter(|(k, _)| **k >= start).collect();
    let page: String = from
        .iter()
        .take(max)
        .map(|((n, t), s)| shown(n, t, s))
        .collect();
    let more = from.get(max).map_or_else(
        || "<IsTruncated>false</IsTruncated>".into(),
        |((n, t), _)| {
            format!("<IsTruncated>true</IsTruncated><NextRecordName>{n}</NextRecordName><NextRecordType>{t}</NextRecordType>")
        },
    );
    (
        StatusCode::OK,
        format!(
            "<ListResourceRecordSetsResponse><ResourceRecordSets>{page}</ResourceRecordSets>{more}<MaxItems>{max}</MaxItems></ListResourceRecordSetsResponse>"
        ),
    )
}

async fn change(
    State(api): State<Shared>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, String) {
    if !signed(&headers) {
        return error(StatusCode::FORBIDDEN, "InvalidClientTokenId");
    }
    let action = xml::text(&body, "Action").unwrap();
    let set = xml::first(&body, "ResourceRecordSet").unwrap();
    let key = (
        xml::text(set, "Name").unwrap(),
        xml::text(set, "Type").unwrap(),
    );
    let ttl: u32 = xml::text(set, "TTL").unwrap().parse().unwrap();
    let values: Vec<String> = xml::all(set, "ResourceRecord")
        .into_iter()
        .map(|r| xml::text(r, "Value").unwrap())
        .collect();
    if values.iter().any(|v| v == "refused") {
        return error(StatusCode::BAD_REQUEST, "InvalidChangeBatch");
    }
    let mut api = api.lock().unwrap();
    match action.as_str() {
        "UPSERT" => {
            api.sets.insert(key, (ttl, values, None));
        }
        "DELETE" => {
            if api.sets.get(&key) != Some(&(ttl, values, None)) {
                return error(StatusCode::BAD_REQUEST, "InvalidChangeBatch");
            }
            api.sets.remove(&key);
        }
        _ => return error(StatusCode::BAD_REQUEST, "InvalidInput"),
    }
    api.changes.push(body);
    (
        StatusCode::OK,
        "<ChangeResourceRecordSetsResponse><ChangeInfo><Id>/change/C1</Id><Status>PENDING</Status></ChangeInfo></ChangeResourceRecordSetsResponse>".into(),
    )
}

async fn start() -> (Shared, Route53) {
    let api: Shared = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let router = Router::new()
        .route("/2013-04-01/hostedzonesbyname", get(zones))
        .route("/2013-04-01/hostedzone/Z1/rrset", get(rrsets).post(change))
        .with_state(api.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (api, Route53::new(&base).unwrap())
}

fn access(zone: &str, key: &str) -> ZoneAccess {
    ZoneAccess {
        zone: zone.into(),
        token: Token::new(format!(
            r#"{{"access_key_id": "{key}", "secret_access_key": "s3cr3t"}}"#
        )),
    }
}

#[test]
fn names_values_and_references_read_back_as_written() {
    assert_eq!(name_of("\\052.Acme.com."), "*.acme.com");
    assert_eq!(name_of("_ever-1.acme.com."), "_ever-1.acme.com");
    assert_eq!(
        plain("TXT", &wire(RecordType::Txt, "a \"b\" \\c")),
        "a \"b\" \\c"
    );
    assert_eq!(wire(RecordType::Cname, "x.example.net"), "x.example.net.");
    assert_eq!(
        parse("www.acme.com/A|192.0.2.1"),
        Some(("www.acme.com", RecordType::A, "192.0.2.1"))
    );
    assert_eq!(
        parse("acme.com/TXT|\"a|b\""),
        Some(("acme.com", RecordType::Txt, "\"a|b\""))
    );
    assert_eq!(parse("acme.com|x"), None);
}

#[tokio::test]
async fn only_a_key_that_reaches_the_public_zone_is_accepted() {
    let (_api, r) = start().await;
    assert!(r.check(&access("acme.com", "AKIDGOOD")).await.is_ok());
    assert!(matches!(
        r.check(&access("acme.com", "AKIDBAD")).await,
        Err(DnsError::Denied(_))
    ));
    assert!(matches!(
        r.check(&access("other.com", "AKIDGOOD")).await,
        Err(DnsError::Denied(_))
    ));
    let not_a_key = ZoneAccess {
        zone: "acme.com".into(),
        token: Token::new("plain-token"),
    };
    assert!(matches!(
        r.check(&not_a_key).await,
        Err(DnsError::Denied(_))
    ));
}

#[tokio::test]
async fn values_join_and_leave_record_sets_and_the_rest_of_a_set_stays() {
    let (api, r) = start().await;
    {
        let mut a = api.lock().unwrap();
        a.sets.insert(
            ("acme.com.".into(), "TXT".into()),
            (3600, vec!["\"v=spf1 -all\"".into()], None),
        );
        a.sets.insert(
            ("cdn.acme.com.".into(), "A".into()),
            (0, Vec::new(), Some("lb-1.example.net.".into())),
        );
        for i in 0..350 {
            a.sets.insert(
                (format!("h{i:03}.acme.com."), "A".into()),
                (3600, vec!["192.0.2.99".into()], None),
            );
        }
    }
    let w = Companions(r);
    let zone = access("acme.com", "AKIDGOOD");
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
        let apex = &a.sets[&("acme.com.".to_owned(), "TXT".to_owned())];
        assert_eq!(apex.0, 3600, "the set keeps its TTL");
        assert_eq!(
            apex.1,
            vec![
                "\"v=spf1 -all\"".to_owned(),
                "\"ever-verify=abc\"".to_owned()
            ]
        );
        assert_eq!(a.changes.len(), 2, "a tag and the value, once");
    }
    let apex = w.records(&zone, "acme.com").await.unwrap();
    assert_eq!(apex.len(), 2);
    assert!(
        apex.iter()
            .any(|z| z.value == "v=spf1 -all" && z.managed.is_none())
    );
    assert!(
        apex.iter()
            .any(|z| z.value == "ever-verify=abc" && z.managed.as_deref() == Some("dnp_1-t"))
    );
    assert_eq!(
        w.records(&zone, "h349.acme.com").await.unwrap().len(),
        1,
        "the second page"
    );
    // An alias is in the way of an address, and nothing joins it.
    let cdn = w.records(&zone, "cdn.acme.com").await.unwrap();
    assert_eq!(
        (cdn[0].kind, cdn[0].managed.is_none()),
        (Some(RecordType::A), true)
    );
    let joined =
        w.0.add(
            &zone,
            &Record {
                name: "cdn.acme.com".into(),
                kind: RecordType::A,
                value: "203.0.113.1".into(),
                ttl: 300,
            },
        )
        .await;
    assert!(matches!(joined, Err(DnsError::Invalid(_))), "{joined:?}");

    w.delete_record(&zone, &reference).await.unwrap();
    w.delete_record(&zone, &reference).await.unwrap();
    let a = api.lock().unwrap();
    assert_eq!(
        a.sets.len(),
        352,
        "the companion's set is deleted, the rest stays"
    );
    assert_eq!(
        a.sets[&("acme.com.".to_owned(), "TXT".to_owned())].1,
        vec!["\"v=spf1 -all\"".to_owned()]
    );
}

#[tokio::test]
async fn a_refused_change_is_invalid() {
    let (_api, r) = start().await;
    let zone = access("acme.com", "AKIDGOOD");
    let refused = r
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
        r.remove(&zone, "garbage").await,
        Err(DnsError::Invalid(_))
    ));
}
