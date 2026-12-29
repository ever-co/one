use ever_one_account_api::testing::{Recording, Subject};
use ever_one_account_api::{AccountError, AccountProvider, Credential, ListPage, kinds};
use serde_json::{Value, json};

use super::{Fixture, INSTANCES, TOKEN, credential, instance, page, settings};

const ID: &str = "snap1628603855";
const NATIVE: &str = "1:snap1628603855";

fn snapshot(parent: u64, id: &str) -> Value {
    json!({
        "tenantId":"DE", "customerId":"54321", "instanceId":parent, "snapshotId":id,
        "createdDate":"2026-03-04T05:06:07.123Z", "autoDeleteDate":"2026-04-04T05:06:07Z",
        "name":"private-label", "description":TOKEN, "imageId":"private-image", "imageName":"private-image",
        "accessUrl":"https://untrusted.invalid", "tags":[TOKEN], "secret":TOKEN
    })
}

fn children(parent: u64, number: u32, total: u32, data: Vec<Value>) -> Recording {
    Recording::get(
        &format!("{INSTANCES}/{parent}/snapshots"),
        &format!("page={number}&size=100"),
        json!({
            "_pagination":{"page":number, "size":100, "totalPages":total.div_ceil(100), "totalElements":total},
            "data":Value::Array(data), "_links":{"next":"https://untrusted.invalid"}
        }),
    )
}

fn detail(parent: u64, data: Vec<Value>) -> Recording {
    Recording::get(
        &format!("{INSTANCES}/{parent}/snapshots/{ID}"),
        "",
        json!({"data":Value::Array(data),"_links":{"self":"https://untrusted.invalid"}}),
    )
}

async fn list(
    f: &Fixture,
    cred: &Credential,
    cursor: Option<&str>,
) -> Result<ListPage, AccountError> {
    let before = f.requests().len();
    let page = f
        .provider
        .list(&f.cx(cred), kinds::SNAPSHOT, cursor)
        .await?;
    assert_eq!(page.calls, 1);
    assert_eq!(f.requests().len(), before + 1);
    Ok(page)
}

async fn first(f: &Fixture, cred: &Credential) -> String {
    let parents = f.provider.snapshots(&f.cx(cred), None).await.unwrap();
    assert!(parents.objects.is_empty());
    parents.next.unwrap()
}

#[tokio::test]
async fn snapshot_access_is_opt_in_even_for_an_enabled_plugin() {
    assert!(
        !settings(&json!({"enabled":true}))
            .unwrap()
            .snapshot_inventory
    );
    assert!(
        !settings(&json!({"snapshot_inventory":true}))
            .unwrap()
            .enabled
    );
    assert!(
        settings(&json!({"enabled":true,"snapshot_inventory":true}))
            .unwrap()
            .snapshot_inventory
    );
    assert!(settings(&json!({"snapshot_inventory":"true"})).is_err());
    let f = Fixture::new().await;
    let cred = f.credential();
    assert_eq!(f.provider.capabilities(), vec![kinds::SERVER]);
    assert!(matches!(
        list(&f, &cred, None).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(matches!(
        f.provider
            .describe(&f.cx(&cred), kinds::SNAPSHOT, NATIVE, false)
            .await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn first_page_probes_child_access_and_reserves_both_requests() {
    let f = Fixture::inventory(true).await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    f.server.answer(page(vec![instance(1), instance(2)], 1, 2));
    let mut denied = children(1, 1, 0, vec![]);
    denied.status = 403;
    f.server.answer(denied);
    assert_eq!(f.provider.inventory_read_cost(kinds::SNAPSHOT, None), 2);
    assert!(matches!(f.provider.list(&cx,kinds::SNAPSHOT,None).await,
        Err(AccountError::Forbidden {kind}) if kind == kinds::SNAPSHOT));
    f.server.answer(children(1, 1, 1, vec![snapshot(1, ID)]));
    f.server.answer(children(2, 1, 0, vec![]));
    let first = f.provider.list(&cx, kinds::SNAPSHOT, None).await.unwrap();
    assert_eq!(first.calls, 2);
    assert_eq!(first.objects[0].native_id, NATIVE);
    assert!(first.next.is_some());
    assert_eq!(
        f.provider
            .inventory_read_cost(kinds::SNAPSHOT, first.next.as_deref()),
        1
    );
    let last = list(&f, &cred, first.next.as_deref()).await.unwrap();
    assert!(last.next.is_none() && last.objects.is_empty());
    assert_eq!(f.requests().len(), 5);
}

#[tokio::test]
async fn one_read_per_step_and_parent_qualified_ids_without_private_metadata() {
    let f = Fixture::inventory(true).await;
    f.server.answer(page(vec![instance(1), instance(2)], 1, 2));
    let mut cred = f.credential();
    let verified = f.provider.verify(&f.cx(&cred)).await.unwrap();
    cred.bind_external_id(&verified.external_id);
    assert_eq!(
        f.provider.capabilities(),
        vec![kinds::SERVER, kinds::SNAPSHOT]
    );
    let mut cursor = Some(first(&f, &cred).await);
    for parent in 1..=2 {
        f.server
            .answer(children(parent, 1, 1, vec![snapshot(parent, ID)]));
        f.server.answer(detail(parent, vec![snapshot(parent, ID)]));
        let listed = list(&f, &cred, cursor.as_deref()).await.unwrap();
        assert_eq!(listed.objects.len(), 1);
        let object = &listed.objects[0];
        assert_eq!(object.kind, kinds::SNAPSHOT);
        assert_eq!(object.native_id, format!("{parent}:{ID}"));
        assert_eq!(object.name, format!("Snapshot {ID}"));
        assert!(object.tags.is_empty() && object.links.is_empty());
        let info = f
            .provider
            .describe(&f.cx(&cred), kinds::SNAPSHOT, &object.native_id, false)
            .await
            .unwrap();
        assert_eq!(info.object, *object);
        assert!(info.values.is_none());
        assert_eq!(
            info.details,
            json!({
                "source_kind":kinds::SERVER, "source_id":parent.to_string(),
                "created_at":"2026-03-04T05:06:07.123Z", "expires_at":"2026-04-04T05:06:07Z"
            })
        );
        let encoded = serde_json::to_string(&listed).unwrap();
        for forbidden in [TOKEN, "private-label", "private-image", "untrusted.invalid"] {
            assert!(!encoded.contains(forbidden));
        }
        cursor = listed.next;
        assert_eq!(cursor.is_none(), parent == 2);
    }
    let requests = f.requests();
    assert_eq!(requests.len(), 6);
    assert!(requests.iter().all(|r| r.method == "GET"
        && r.path.starts_with(INSTANCES)
        && !r.query.contains(TOKEN)
        && r.body.is_empty()));
}

#[tokio::test]
async fn snapshot_subpages_pin_count_and_move_to_the_next_parent_after_the_last_row() {
    let f = Fixture::inventory(true).await;
    let cred = f.credential();
    f.server.answer(page(vec![instance(1), instance(2)], 1, 2));
    let start = first(&f, &cred).await;
    let rows = (1..=100)
        .map(|id| snapshot(1, &format!("snap{id}")))
        .collect::<Vec<_>>();
    f.server.answer(children(1, 1, 5001, rows.clone()));
    assert!(matches!(
        list(&f, &cred, Some(&start)).await,
        Err(AccountError::Invalid(_))
    ));
    f.server.answer(children(1, 1, 101, rows));
    let batch = list(&f, &cred, Some(&start)).await.unwrap();
    assert_eq!(batch.objects.len(), 100);
    let cursor = batch.next.unwrap();
    for bad in [
        children(
            1,
            2,
            102,
            vec![snapshot(1, "snap101"), snapshot(1, "snap102")],
        ),
        children(1, 2, 101, vec![]),
        children(1, 2, 101, vec![snapshot(2, "snap101")]),
    ] {
        f.server.answer(bad);
        assert!(matches!(
            list(&f, &cred, Some(&cursor)).await,
            Err(AccountError::Invalid(_))
        ));
    }
    f.server
        .answer(children(1, 2, 101, vec![snapshot(1, "snap101")]));
    let last = list(&f, &cred, Some(&cursor)).await.unwrap();
    assert_eq!(last.objects[0].native_id, "1:snap101");
    f.server.answer(children(2, 1, 0, vec![]));
    let empty = list(&f, &cred, Some(&last.next.unwrap())).await.unwrap();
    assert!(empty.objects.is_empty() && empty.next.is_none());
}

#[tokio::test]
async fn instance_page_boundary_checks_parent_identity_uniqueness_and_count() {
    let f = Fixture::inventory(true).await;
    let cred = f.credential();
    let mut cursor = first(&f, &cred).await;
    for parent in 1..=100 {
        f.server.answer(children(parent, 1, 0, vec![]));
        cursor = list(&f, &cred, Some(&cursor)).await.unwrap().next.unwrap();
    }
    let mut wrong = instance(101);
    wrong["customerId"] = json!("other");
    for bad in [
        page(vec![wrong], 2, 101),
        page(vec![instance(1)], 2, 101),
        page(vec![instance(101), instance(102)], 2, 102),
    ] {
        f.server.answer(bad);
        assert!(matches!(
            list(&f, &cred, Some(&cursor)).await,
            Err(AccountError::Invalid(_))
        ));
    }
    f.server.answer(page(vec![instance(101)], 2, 101));
    let parents = list(&f, &cred, Some(&cursor)).await.unwrap();
    assert!(parents.objects.is_empty());
    let continuation = parents.next.unwrap();
    let rewound = continuation.replace("\"index\":100", "\"index\":0");
    let before = f.requests().len();
    assert!(matches!(
        list(&f, &cred, Some(&rewound)).await,
        Err(AccountError::Invalid(_))
    ));
    assert_eq!(f.requests().len(), before);
    f.server
        .answer(children(101, 1, 1, vec![snapshot(101, ID)]));
    let last = list(&f, &cred, Some(&continuation)).await.unwrap();
    assert_eq!(last.objects[0].native_id, format!("101:{ID}"));
    assert!(last.next.is_none());
}

#[tokio::test]
async fn invalid_parent_pages_and_partial_snapshot_pages_never_count_as_empty_successes() {
    let f = Fixture::inventory(true).await;
    let cred = f.credential();
    for bad in [
        page(vec![], 1, 0),
        page(vec![instance(1)], 1, 2),
        page((1..=100).map(instance).collect(), 1, 1001),
    ] {
        f.server.answer(bad);
        assert!(matches!(
            list(&f, &cred, None).await,
            Err(AccountError::Invalid(_))
        ));
    }
    f.server.answer(page(vec![instance(1)], 1, 1));
    let cursor = first(&f, &cred).await;
    let mut partial = children(1, 1, 0, vec![]);
    partial
        .headers
        .insert("Content-Range".into(), "items 1-1/3".into());
    for bad in [
        partial,
        children(1, 1, 1, vec![]),
        children(1, 1, 2, vec![snapshot(1, ID), snapshot(1, ID)]),
        Recording::get(
            &format!("{INSTANCES}/1/snapshots"),
            "page=1&size=100",
            json!({"data":[]}),
        ),
    ] {
        f.server.answer(bad);
        assert!(matches!(
            list(&f, &cred, Some(&cursor)).await,
            Err(AccountError::Invalid(_))
        ));
    }
    for field in ["page", "size", "totalPages", "totalElements"] {
        let mut bad = children(1, 1, 1, vec![snapshot(1, ID)]);
        bad.body["_pagination"][field] = json!(2);
        f.server.answer(bad);
        assert!(matches!(
            list(&f, &cred, Some(&cursor)).await,
            Err(AccountError::Invalid(_))
        ));
    }
}

#[tokio::test]
async fn every_snapshot_must_match_parent_tenant_customer_and_safe_metadata() {
    let f = Fixture::inventory(true).await;
    let cred = f.credential();
    let cursor = first(&f, &cred).await;
    for (field, value) in [
        ("tenantId", json!("US")),
        ("customerId", json!("other")),
        ("instanceId", json!(2)),
        ("tenantId", Value::Null),
        ("customerId", Value::Null),
        ("instanceId", json!(0)),
        ("createdDate", json!("secret")),
        ("autoDeleteDate", json!("2026-02-31T00:00:00Z")),
        ("snapshotId", json!("../other")),
        ("snapshotId", json!(TOKEN)),
    ] {
        let mut wrong = snapshot(1, ID);
        wrong[field] = value;
        f.server
            .answer(children(1, 1, 2, vec![snapshot(1, "snap1"), wrong.clone()]));
        f.server.answer(detail(1, vec![wrong]));
        assert!(matches!(
            list(&f, &cred, Some(&cursor)).await,
            Err(AccountError::Invalid(_))
        ));
        assert!(matches!(
            f.provider
                .describe(&f.cx(&cred), kinds::SNAPSHOT, NATIVE, false)
                .await,
            Err(AccountError::Invalid(_))
        ));
    }
    for bad in [
        vec![],
        vec![snapshot(1, "another")],
        vec![snapshot(1, ID), snapshot(1, ID)],
    ] {
        f.server.answer(detail(1, bad));
        assert!(matches!(
            f.provider
                .describe(&f.cx(&cred), kinds::SNAPSHOT, NATIVE, false)
                .await,
            Err(AccountError::Invalid(_))
        ));
    }
}

#[tokio::test]
async fn reject_unsafe_paths_arbitrary_cursors_and_changed_bindings_before_network() {
    let f = Fixture::inventory(true).await;
    let cred = f.credential();
    let cursor = first(&f, &cred).await;
    for bad in [
        String::new(),
        "https://untrusted.invalid".into(),
        "2:101".into(),
        "x".repeat(22_001),
        cursor.replace("DE:54321", "US:54321"),
        cursor.replace("\"page\":1", "\"page\":2"),
        cursor.replace("\"index\":0", "\"index\":101"),
        cursor.replace("[1,2,", "[1,1,"),
    ] {
        assert_ne!(bad, cursor);
        assert!(matches!(
            list(&f, &cred, Some(&bad)).await,
            Err(AccountError::Invalid(_))
        ));
    }
    for bad in [
        "",
        "1",
        "1:",
        "1:/other",
        "1:../other",
        "1:snap?query",
        "1:snap#tag",
        "1:a:b",
        "1:%2F",
        "01:snap",
        "+1:snap",
        "0:snap",
        "9223372036854775808:snap",
    ] {
        assert!(matches!(
            f.provider
                .describe(&f.cx(&cred), kinds::SNAPSHOT, bad, false)
                .await,
            Err(AccountError::Invalid(_))
        ));
    }
    assert!(matches!(
        f.provider
            .describe(&f.cx(&cred), kinds::SNAPSHOT, NATIVE, true)
            .await,
        Err(AccountError::Unsupported(_))
    ));
    let mut changed = credential("US", "54321", TOKEN);
    assert!(matches!(
        list(&f, &changed, Some(&cursor)).await,
        Err(AccountError::Invalid(_))
    ));
    changed.bind_external_id("DE:54321");
    assert!(matches!(
        list(&f, &changed, None).await,
        Err(AccountError::Unauthorized(_))
    ));
    assert!(matches!(
        f.provider
            .describe(&f.cx(&changed), kinds::SNAPSHOT, NATIVE, false)
            .await,
        Err(AccountError::Unauthorized(_))
    ));
    assert_eq!(f.requests().len(), 1);
}

#[tokio::test]
async fn denied_missing_and_rate_limited_snapshot_reads_keep_their_error_class() {
    let f = Fixture::inventory(true).await;
    let cred = f.credential();
    let cursor = first(&f, &cred).await;
    for code in [401, 403, 404, 429, 503, 206, 307] {
        let mut bad = children(1, 1, 0, vec![]);
        bad.status = code;
        bad.body = json!({"message":TOKEN});
        bad.headers.insert("Location".into(), "/elsewhere".into());
        f.server.answer(bad);
        let error = list(&f, &cred, Some(&cursor)).await.unwrap_err();
        assert!(!error.to_string().contains(TOKEN));
        match code {
            401 => assert!(matches!(error, AccountError::Unauthorized(_))),
            403 => assert_eq!(
                error,
                AccountError::Forbidden {
                    kind: kinds::SNAPSHOT.into()
                }
            ),
            404 => assert_eq!(error, AccountError::NotFound),
            429 => assert!(matches!(error, AccountError::RateLimited { .. })),
            503 => assert!(matches!(error, AccountError::Transient(_))),
            _ => assert!(matches!(error, AccountError::Invalid(_))),
        }
    }
    assert_eq!(f.requests().len(), 8);
}
