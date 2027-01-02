#![allow(clippy::unwrap_used, reason = "assertions on local fixtures")]

use std::time::{Duration, Instant};

use ever_one_account_api::testing::{Recording, RecordingStandIn};
use ever_one_account_api::{AccountError, Credential, InventoryPreview, ProviderObject, kinds};
use serde_json::{Value, json};

use super::{Hetzner, MAX_PAGE_BYTES, SERVERS, enabled};

const TOKEN: &str = "local-fixture-only";

fn row(id: u64) -> Value {
    json!({
        "id":id,"name":format!("node-{id}"),"status":"running",
        "location":{"name":"fsn1","description":"private"},
        "server_type":{"name":"cpx22","cores":2,"memory":4,"architecture":"x86","disk":80},
        "primary_disk_size":60,
        "public_net":{"ipv4":{"ip":"45.33.1.1","blocked":false,"dns_ptr":"private"},
            "ipv6":{"ip":"2a01:4f8::/64"},"firewalls":[1],"floating_ips":[2]},
        "image":{"description":"private"},"private_net":[{"ip":"10.1.2.3"}],"labels":{"token":TOKEN},
        "user_data":TOKEN,"root_password":TOKEN,"ssh_keys":[TOKEN]
    })
}

fn page(number: usize, total: usize, rows: Vec<Value>) -> Recording {
    let last = total.div_ceil(50).max(1);
    let mut answer = Recording::get(
        SERVERS,
        &format!("page={number}&per_page=50&sort=id:asc"),
        json!({
            "servers":Value::Array(rows),"meta":{"pagination":{
                "page":number,"per_page":50,"previous_page":(number>1).then_some(number-1),
                "next_page":(number<last).then_some(number+1),"last_page":last,"total_entries":total
            }}
        }),
    );
    answer
        .headers
        .insert("Link".into(), "<https://other.invalid/>; rel=next".into());
    answer
}

struct Fixture {
    server: RecordingStandIn,
    provider: Hetzner,
}
impl Fixture {
    async fn new(answers: Vec<Recording>) -> Self {
        let server = RecordingStandIn::start(answers).await.unwrap();
        server.require_bearer(TOKEN);
        Self {
            provider: Hetzner::new(server.url()).unwrap(),
            server,
        }
    }
    async fn preview(&self) -> Result<Vec<ProviderObject>, AccountError> {
        self.provider
            .preview(&Credential::new().with("token", TOKEN), deadline())
            .await
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[tokio::test]
async fn returns_only_safe_server_metadata_and_follows_local_page_numbers() {
    let f = Fixture::new(vec![
        page(1, 51, (1..=50).map(row).collect()),
        page(2, 51, vec![row(9_007_199_254_740_993)]),
    ])
    .await;
    assert_eq!(f.provider.id(), "hetzner");
    assert_eq!(f.provider.title(), "Hetzner Cloud");
    let objects = f.preview().await.unwrap();
    assert_eq!(objects.len(), 51);
    assert_eq!(objects[50].native_id, "9007199254740993");
    let first = &objects[0];
    assert_eq!(first.kind, kinds::SERVER);
    assert_eq!(first.name, "node-1");
    assert_eq!(first.state.as_str(), "running");
    assert_eq!(
        json!(first.facts),
        json!({
            "region":"fsn1","size":"cpx22","vcpus":2,"memory_gb":4,"disk_gb":60,
            "architecture":"x86","status":"running","ipv4":"45.33.1.1"
        })
    );
    assert!(first.links.is_empty() && first.tags.is_empty());
    let serialized = serde_json::to_string(&objects).unwrap();
    for forbidden in ["private", "10.1.2.3", "2a01", TOKEN] {
        assert!(!serialized.contains(forbidden));
    }
    let calls = f.server.requests();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|r| r.method == "GET"
        && r.path == SERVERS
        && r.body.is_empty()
        && !r.query.contains(TOKEN)));
}

#[tokio::test]
async fn empty_and_unknown_totals_are_handled_without_inventing_a_project() {
    let f = Fixture::new(vec![page(1, 0, vec![])]).await;
    assert!(f.preview().await.unwrap().is_empty());
    let mut answer = page(1, 1, vec![row(1)]);
    answer.body["meta"]["pagination"]["last_page"] = Value::Null;
    answer.body["meta"]["pagination"]["total_entries"] = Value::Null;
    f.server.answer(answer);
    assert_eq!(f.preview().await.unwrap().len(), 1);
}

#[tokio::test]
async fn filters_unsafe_names_addresses_and_unrecognized_status() {
    let f = Fixture::new(vec![]).await;
    for ip in [
        "127.0.0.1",
        "10.0.0.4",
        "192.168.3.2",
        "169.254.169.254",
        "168.63.129.16",
        "invalid",
    ] {
        let mut server = row(1);
        server["name"] = json!(TOKEN);
        server["public_net"]["ipv4"]["ip"] = json!(ip);
        server["status"] = json!(TOKEN);
        f.server.answer(page(1, 1, vec![server]));
        let result = f.preview().await.unwrap();
        assert_eq!(result[0].name, "1");
        assert_eq!(result[0].facts["status"], "unknown");
        assert!(!result[0].facts.contains_key("ipv4"));
    }
    let mut blocked = row(1);
    blocked["status"] = json!("off");
    blocked["public_net"]["ipv4"]["blocked"] = json!(true);
    let mut migrating = row(2);
    migrating["public_net"]["ipv4"] = Value::Null;
    migrating["status"] = json!("migrating");
    f.server.answer(page(1, 2, vec![blocked, migrating]));
    let result = f.preview().await.unwrap();
    assert_eq!(result[0].state.as_str(), "stopped");
    assert_eq!(result[1].facts["status"], "migrating");
    assert!(result.iter().all(|r| !r.facts.contains_key("ipv4")));
}

#[tokio::test]
async fn no_partial_results_on_changed_totals_inconsistent_metadata_or_bad_rows() {
    let f = Fixture::new(vec![]).await;
    for bad in [
        page(1, 2, vec![row(1)]),
        page(1, 2, vec![row(1), row(1)]),
        page(1, 1, vec![row(0)]),
        page(1, 1, vec![json!({"id":1})]),
        page(1, 501, (1..=50).map(row).collect()),
    ] {
        f.server.answer(bad);
        assert!(matches!(f.preview().await, Err(AccountError::Invalid(_))));
    }
    for field in ["next_page", "last_page", "total_entries", "previous_page"] {
        let mut bad = page(1, 1, vec![row(1)]);
        bad.body["meta"]["pagination"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        f.server.answer(bad);
        assert!(matches!(f.preview().await, Err(AccountError::Invalid(_))));
    }
    f.server.answer(page(1, 51, (1..=50).map(row).collect()));
    for bad in [
        page(2, 52, vec![row(51), row(52)]),
        page(2, 51, vec![row(50)]),
    ] {
        f.server.answer(bad);
        assert!(matches!(f.preview().await, Err(AccountError::Invalid(_))));
    }
    let mut looped = page(1, 51, (1..=50).map(row).collect());
    looped.body["meta"]["pagination"]["next_page"] = json!(1);
    f.server.answer(looped);
    assert!(matches!(f.preview().await, Err(AccountError::Invalid(_))));
}

#[tokio::test]
async fn stops_at_500_even_without_totals() {
    let mut answers = Vec::new();
    for n in 1..=10 {
        let start = (n - 1) * 50 + 1;
        let mut answer = page(
            n,
            501,
            (start..start + 50)
                .map(|id| row(u64::try_from(id).unwrap()))
                .collect(),
        );
        answer.body["meta"]["pagination"]["total_entries"] = Value::Null;
        answer.body["meta"]["pagination"]["last_page"] = Value::Null;
        answers.push(answer);
    }
    let f = Fixture::new(answers).await;
    assert!(matches!(f.preview().await, Err(AccountError::Invalid(_))));
    assert_eq!(f.server.requests().len(), 10);
    f.server
        .answer(page(10, 500, (451..=500).map(row).collect()));
    assert_eq!(f.preview().await.unwrap().len(), 500);
}

#[tokio::test]
async fn credentials_and_deadline_are_checked_before_the_first_request() {
    let f = Fixture::new(vec![]).await;
    for bad in [
        Credential::new(),
        Credential::new().with("token", ""),
        Credential::new().with("token", "Bearer text"),
        Credential::new().with("token", "a\nb"),
        Credential::new().with("token", "x".repeat(257)),
        Credential::new()
            .with("token", TOKEN)
            .with("project", "other"),
    ] {
        assert!(matches!(
            f.provider.preview(&bad, deadline()).await,
            Err(AccountError::Invalid(_))
        ));
    }
    assert!(matches!(
        f.provider
            .preview(&Credential::new().with("token", TOKEN), Instant::now())
            .await,
        Err(AccountError::Transient(_))
    ));
    assert!(f.server.requests().is_empty());
}

#[tokio::test]
async fn refuses_redirects_oversized_answers_and_upstream_error_text() {
    let f = Fixture::new(vec![]).await;
    let refused = f
        .provider
        .preview(&Credential::new().with("token", "revoked"), deadline())
        .await;
    assert!(matches!(refused, Err(AccountError::Unauthorized(_))));
    let backoff = Duration::from_secs(9);
    f.server.rate_limit_next(1, backoff);
    assert_eq!(
        f.preview().await.unwrap_err(),
        AccountError::RateLimited {
            retry_after: Some(backoff)
        }
    );
    for status in [302, 403, 500] {
        let mut answer = page(1, 0, vec![]);
        answer.status = status;
        answer.body = json!({"message":TOKEN});
        answer
            .headers
            .insert("Location".into(), format!("{}/other", f.server.url()));
        f.server.answer(answer);
        let err = f.preview().await.unwrap_err();
        assert!(!err.to_string().contains(TOKEN));
    }
    assert!(f.server.requests().iter().all(|r| r.path == SERVERS));
    let mut big = page(1, 0, vec![]);
    big.body["unused"] = json!("x".repeat(MAX_PAGE_BYTES));
    f.server.answer(big);
    assert!(matches!(f.preview().await, Err(AccountError::Invalid(_))));
}

#[test]
fn off_by_default_no_custom_endpoints() {
    assert!(!enabled(&Value::Null).unwrap());
    assert!(!enabled(&json!({})).unwrap());
    assert!(enabled(&json!({"enabled":true})).unwrap());
    assert!(enabled(&json!({"enabled":true,"api_base":"https://other.invalid"})).is_err());
}
