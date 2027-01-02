//! A-H60-1, the real half (spec 081): the DigitalOcean account provider passes the
//! conformance suite on recorded answers served by the recording stand-in (every request a GET,
//! paging complete, a 429 honoured, a revoked token refused), and each kind's answer becomes its
//! objects field for field, a managed database's connection fields never among them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_account_api::testing::{Recorded, Recording, RecordingStandIn, Subject, run};
use ever_one_account_api::{AccountCx, AccountError, AccountProvider, Credential, kinds};
use ever_one_cloud_api::inventory::{CloudError, CloudInventory};
use ever_one_cloud_api::{CloudProvider, Credentials};
use ever_one_core::WorkspaceId;
use ever_one_plugin_cloud_digitalocean::{DigitalOcean, account_provider, inventory};
use serde_json::{Value, json};

const GOOD: &str = "dop_v1_good_recorded_token";
const REVOKED: &str = "dop_v1_revoked_recorded_token";
const DB_PASSWORD: &str = "SENTINEL-DO-DB-PASSWORD-0001";

/// Every recorded answer of `tests/recorded`.
fn recorded() -> Vec<Recording> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recorded");
    let mut all = Vec::new();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    for file in files {
        all.extend(RecordingStandIn::load(&file).unwrap());
    }
    assert!(all.len() > 10, "the recorded answers are there");
    all
}

/// The listing answers of `path`, page after page.
fn listing(all: &[Recording], path: &str) -> Vec<Value> {
    let mut pages: Vec<&Recording> = all
        .iter()
        .filter(|r| r.path == path && !r.query.is_empty())
        .collect();
    pages.sort_by(|a, b| a.query.cmp(&b.query));
    pages.iter().map(|r| r.body.clone()).collect()
}

struct OnRecorded {
    stand_in: RecordingStandIn,
    account: Arc<dyn AccountProvider>,
    workspace: WorkspaceId,
}

#[async_trait]
impl Subject for OnRecorded {
    fn provider(&self) -> Arc<dyn AccountProvider> {
        self.account.clone()
    }
    fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
    fn credential(&self) -> Credential {
        Credential::new().with("token", GOOD)
    }
    fn revoked(&self) -> Credential {
        Credential::new().with("token", REVOKED)
    }
    fn expected(&self) -> BTreeMap<String, BTreeSet<String>> {
        let ids = |list: &[&str]| {
            list.iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>()
        };
        BTreeMap::from([
            (
                kinds::SERVER.to_owned(),
                ids(&["3164441", "3164442", "3164443", "3164444", "3164445"]),
            ),
            (
                kinds::VOLUME.to_owned(),
                ids(&[
                    "506f78a4-e098-11e5-ad9f-000f53306ae1",
                    "506f78a4-e098-11e5-ad9f-000f53306ae2",
                    "506f78a4-e098-11e5-ad9f-000f53306ae3",
                ]),
            ),
            (
                kinds::ADDRESS.to_owned(),
                ids(&["203.0.113.50", "203.0.113.51"]),
            ),
            (
                kinds::FIREWALL.to_owned(),
                ids(&["bb4b2611-3d72-467b-8602-280330ecd65c"]),
            ),
            (
                kinds::BALANCER.to_owned(),
                ids(&["4de7ac8b-495b-4884-9a69-1050c6793cd6"]),
            ),
            (
                kinds::DATABASE.to_owned(),
                ids(&["9cc10173-e9ea-4176-9dbc-a4cee4c4ff30"]),
            ),
            (
                kinds::CLUSTER.to_owned(),
                ids(&["bd5f5959-5e1e-4205-a714-a914373942af"]),
            ),
            (kinds::ZONE.to_owned(), ids(&["example.test"])),
        ])
    }
    async fn rate_limit_next(&self, retry_after: Duration) {
        self.stand_in.rate_limit_next(1, retry_after);
    }
    fn requests(&self) -> Vec<Recorded> {
        self.stand_in.requests()
    }
}

async fn subject() -> OnRecorded {
    let stand_in = RecordingStandIn::start(recorded()).await.unwrap();
    stand_in.require_bearer(GOOD);
    let cloud: Arc<dyn CloudProvider> =
        Arc::new(DigitalOcean::new(stand_in.url(), "ubuntu-24-04-x64", 2, None).unwrap());
    let account: Arc<dyn AccountProvider> = Arc::new(account_provider(cloud).unwrap());
    OnRecorded {
        stand_in,
        account,
        workspace: WorkspaceId::new(),
    }
}

#[tokio::test]
async fn the_conformance_suite_passes_on_recorded_answers() {
    let subject = subject().await;
    let report = run(&subject).await.unwrap_or_else(|f| panic!("{f:#?}"));
    assert_eq!(report.kinds, inventory::KINDS.len());
    assert_eq!(report.objects, 15);
    assert_eq!(
        report.pages,
        3 + 2 + 6,
        "droplets in 3 pages, volumes in 2, the rest in 1"
    );
    let requests = subject.stand_in.requests();
    assert!(requests.iter().all(|r| r.method == "GET"), "{requests:?}");
    // Paging asked for page numbers on the configured endpoint, never the address an answer named.
    assert!(
        requests
            .iter()
            .any(|r| r.path == "/v2/droplets" && r.query == "page=3&per_page=2")
    );
    assert_eq!(subject.account.id(), "digitalocean");
    assert_eq!(subject.account.source_kind(), "account.digitalocean");
    assert_eq!(subject.account.rate_budget().per_hour, 5_000);
}

/// One object per answer field: what a listing of `kind` maps to, by native id.
fn objects(kind: &str, path: &str) -> BTreeMap<String, Value> {
    let all = recorded();
    listing(&all, path)
        .iter()
        .flat_map(|body| inventory::objects_of(kind, body))
        .map(|o| (o.native_id.clone(), serde_json::to_value(&o).unwrap()))
        .collect()
}

#[test]
fn each_kind_maps_its_recorded_answer_field_for_field() {
    let servers = objects(kinds::SERVER, "/v2/droplets");
    let web = &servers["3164441"];
    assert_eq!(web["name"], "web-1");
    assert_eq!(web["state"], "running");
    assert_eq!(
        web["facts"],
        json!({ "region": "fra1", "size": "s-1vcpu-2gb", "vcpus": 1, "memory_mib": 2048,
                "disk_gb": 50, "image": "ubuntu-24-04-x64", "ipv4": "203.0.113.11",
                "private_ipv4": "10.10.0.191", "status": "active",
                "created_at": "2026-03-01T10:00:00Z", "monthly_estimate": 1200,
                "estimate_basis": "provider_list" })
    );
    assert_eq!(
        web["links"],
        json!([{ "rel": "mounts", "kind": "cloud.volume",
                 "native_id": "506f78a4-e098-11e5-ad9f-000f53306ae1" }])
    );
    assert_eq!(servers["3164443"]["state"], "stopped");
    assert_eq!(servers["3164445"]["state"], "unknown");

    let volumes = objects(kinds::VOLUME, "/v2/volumes");
    assert_eq!(
        volumes["506f78a4-e098-11e5-ad9f-000f53306ae1"]["facts"],
        json!({ "region": "fra1", "size_gb": 100, "filesystem": "ext4", "attached": true })
    );
    assert_eq!(
        volumes["506f78a4-e098-11e5-ad9f-000f53306ae2"]["facts"]["attached"],
        false
    );

    let addresses = objects(kinds::ADDRESS, "/v2/reserved_ips");
    assert_eq!(
        addresses["203.0.113.50"]["facts"],
        json!({ "ip": "203.0.113.50", "family": "ipv4", "region": "fra1", "assigned": true })
    );
    assert_eq!(
        addresses["203.0.113.50"]["links"][0]["native_id"],
        "3164441"
    );
    assert_eq!(addresses["203.0.113.51"]["links"], json!([]));

    let firewalls = objects(kinds::FIREWALL, "/v2/firewalls");
    assert_eq!(
        firewalls["bb4b2611-3d72-467b-8602-280330ecd65c"]["facts"],
        json!({ "inbound": [ { "port": "443", "protocol": "tcp", "sources": 2 },
                             { "port": "22", "protocol": "tcp", "sources": 1 } ],
                "outbound_rules": 1, "applies_to_count": 2 })
    );

    let balancers = objects(kinds::BALANCER, "/v2/load_balancers");
    let lb = &balancers["4de7ac8b-495b-4884-9a69-1050c6793cd6"];
    assert_eq!(
        lb["facts"],
        json!({ "region": "fra1", "ip": "203.0.113.60",
                "forwarding": [{ "entry": "https:443", "target": "http:80" }],
                "health_path": "/health", "targets_count": 2 })
    );
    assert_eq!(lb["links"].as_array().unwrap().len(), 2);

    let clusters = objects(kinds::CLUSTER, "/v2/kubernetes/clusters");
    assert_eq!(
        clusters["bd5f5959-5e1e-4205-a714-a914373942af"]["facts"],
        json!({ "version": "1.31.1-do.0", "region": "fra1",
                "pools": [{ "count": 3, "size": "s-2vcpu-4gb" }],
                "api_host": "https://bd5f5959-5e1e-4205-a714-a914373942af.k8s.ondigitalocean.com",
                "ha": true })
    );

    let zones = objects(kinds::ZONE, "/v2/domains");
    assert_eq!(
        zones["example.test"]["facts"],
        json!({ "name": "example.test", "records": 6, "ttl": 1800,
                "name_servers": ["ns1.digitalocean.com", "ns2.digitalocean.com",
                                 "ns3.digitalocean.com"] })
    );
}

/// A managed database's password never leaves the adapter (control: the
/// database is listed, by name, with its configuration).
#[test]
fn a_databases_connection_fields_never_leave_the_adapter() {
    let all = recorded();
    let raw = serde_json::to_string(&listing(&all, "/v2/databases")).unwrap();
    assert!(
        raw.contains(DB_PASSWORD),
        "control: the recorded answer carries it"
    );
    let databases = objects(kinds::DATABASE, "/v2/databases");
    let db = &databases["9cc10173-e9ea-4176-9dbc-a4cee4c4ff30"];
    assert!(!db.to_string().contains(DB_PASSWORD), "{db}");
    assert!(
        !db.to_string().contains("orders-db.example.test"),
        "no host either: {db}"
    );
    assert_eq!(db["name"], "orders-db");
    assert_eq!(
        db["facts"],
        json!({ "engine": "pg", "version": "16", "size": "db-s-2vcpu-4gb", "nodes": 2,
                "region": "fra1", "status": "online", "standby": true })
    );
}

#[tokio::test]
async fn describe_reads_one_object_and_refuses_an_id_that_is_not_one() {
    let subject = subject().await;
    let credential = Credential::new().with("token", GOOD);
    let cx = AccountCx {
        workspace: subject.workspace,
        connection: "acc_1",
        credential: &credential,
        deadline: Instant::now() + Duration::from_mins(1),
    };
    let db = subject
        .account
        .describe(
            &cx,
            kinds::DATABASE,
            "9cc10173-e9ea-4176-9dbc-a4cee4c4ff30",
            false,
        )
        .await
        .unwrap();
    assert_eq!(db.object.name, "orders-db");
    assert!(!format!("{db:?}").contains(DB_PASSWORD));
    assert!(!db.details.to_string().contains(DB_PASSWORD));
    let web = subject
        .account
        .describe(&cx, kinds::SERVER, "3164441", false)
        .await
        .unwrap();
    assert_eq!(web.object.facts["ipv4"], "203.0.113.11");
    assert_eq!(
        subject
            .account
            .describe(&cx, kinds::SERVER, "999", false)
            .await
            .unwrap_err(),
        AccountError::NotFound
    );
    // An id that could leave the path is refused before any request.
    let before = subject.stand_in.requests().len();
    assert!(matches!(
        subject
            .account
            .describe(&cx, kinds::SERVER, "../account", false)
            .await,
        Err(AccountError::Invalid(_))
    ));
    assert_eq!(subject.stand_in.requests().len(), before);
    assert!(
        subject
            .stand_in
            .requests()
            .iter()
            .all(|r| r.method == "GET")
    );
}

/// A provider that also sends one write (a `POST` through the same plugin, as `create` would): the
/// suite must fail it, so a pass above is not vacuous.
struct AlsoWrites {
    inner: Arc<dyn AccountProvider>,
    cloud: Arc<DigitalOcean>,
    wrote: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl AccountProvider for AlsoWrites {
    fn id(&self) -> &'static str {
        self.inner.id()
    }
    fn source_kind(&self) -> &'static str {
        self.inner.source_kind()
    }
    fn title(&self) -> &'static str {
        self.inner.title()
    }
    fn family(&self) -> ever_one_account_api::Family {
        self.inner.family()
    }
    fn connect_methods(&self) -> Vec<ever_one_account_api::ConnectMethod> {
        self.inner.connect_methods()
    }
    fn capabilities(&self) -> Vec<&'static str> {
        self.inner.capabilities()
    }
    fn rate_budget(&self) -> ever_one_account_api::RateBudget {
        self.inner.rate_budget()
    }
    async fn verify(
        &self,
        cx: &AccountCx<'_>,
    ) -> Result<ever_one_account_api::Verified, AccountError> {
        self.inner.verify(cx).await
    }
    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ever_one_account_api::ListPage, AccountError> {
        if !self.wrote.swap(true, std::sync::atomic::Ordering::SeqCst) {
            // One delete, answered or not, is one write.
            let _ = self
                .cloud
                .delete(&Credentials::Token(GOOD.into()), "3164441")
                .await;
        }
        self.inner.list(cx, kind, page).await
    }
    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<ever_one_account_api::Described, AccountError> {
        self.inner.describe(cx, kind, native_id, values).await
    }
}

/// A provider that drops the next page after page 2 of the droplets: page 3's droplet is never
/// listed, and the suite must say so.
struct SkipsAPage(Arc<dyn AccountProvider>);

#[async_trait]
impl AccountProvider for SkipsAPage {
    fn id(&self) -> &'static str {
        self.0.id()
    }
    fn source_kind(&self) -> &'static str {
        self.0.source_kind()
    }
    fn title(&self) -> &'static str {
        self.0.title()
    }
    fn family(&self) -> ever_one_account_api::Family {
        self.0.family()
    }
    fn connect_methods(&self) -> Vec<ever_one_account_api::ConnectMethod> {
        self.0.connect_methods()
    }
    fn capabilities(&self) -> Vec<&'static str> {
        self.0.capabilities()
    }
    fn rate_budget(&self) -> ever_one_account_api::RateBudget {
        self.0.rate_budget()
    }
    async fn verify(
        &self,
        cx: &AccountCx<'_>,
    ) -> Result<ever_one_account_api::Verified, AccountError> {
        self.0.verify(cx).await
    }
    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ever_one_account_api::ListPage, AccountError> {
        let mut listed = self.0.list(cx, kind, page).await?;
        if kind == kinds::SERVER && page == Some("2") {
            listed.next = None;
        }
        Ok(listed)
    }
    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<ever_one_account_api::Described, AccountError> {
        self.0.describe(cx, kind, native_id, values).await
    }
}

/// The suite on these recordings is not vacuous: one write, or one skipped page, fails it.
/// (The control is `the_conformance_suite_passes_on_recorded_answers`.)
#[tokio::test]
async fn the_suite_fails_a_provider_that_writes_once_or_skips_a_page() {
    let base = subject().await;
    let cloud =
        Arc::new(DigitalOcean::new(base.stand_in.url(), "ubuntu-24-04-x64", 2, None).unwrap());
    let writes = OnRecorded {
        account: Arc::new(AlsoWrites {
            inner: base.account.clone(),
            cloud,
            wrote: std::sync::atomic::AtomicBool::new(false),
        }),
        ..base
    };
    let failures = run(&writes).await.expect_err("one write fails the suite");
    assert!(
        failures
            .iter()
            .any(|f| f.starts_with("read only: the provider sent DELETE /v2/droplets/3164441")),
        "{failures:#?}"
    );

    let base = subject().await;
    let skips = OnRecorded {
        account: Arc::new(SkipsAPage(base.account.clone())),
        ..base
    };
    let failures = run(&skips)
        .await
        .expect_err("a skipped page fails the suite");
    assert!(
        failures
            .iter()
            .any(|f| f.starts_with("paging: cloud.server never listed") && f.contains("3164445")),
        "{failures:#?}"
    );
}

/// A request ends by the caller's deadline, not after the plugin's own 15
/// seconds. The stand-in accepts the connection and never answers. Control: a recorded answer
/// within the same deadline reads.
#[tokio::test]
async fn a_request_ends_by_the_callers_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = format!("http://{}", listener.local_addr().unwrap());
    let held = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            open.push(socket);
        }
    });
    let cloud: Arc<dyn CloudProvider> =
        Arc::new(DigitalOcean::new(&silent, "ubuntu-24-04-x64", 2, None).unwrap());
    let account = account_provider(cloud).unwrap();
    let credential = Credential::new().with("token", GOOD);
    let mut cx = AccountCx {
        workspace: WorkspaceId::new(),
        connection: "acc_1",
        credential: &credential,
        deadline: Instant::now(),
    };
    // The fastest of three counts: a machine that stood still once did not miss the deadline.
    let mut fastest = Duration::MAX;
    for _ in 0..3 {
        let started = Instant::now();
        cx.deadline = started + Duration::from_millis(300);
        let answer = account.list(&cx, kinds::SERVER, None).await;
        fastest = fastest.min(started.elapsed());
        assert!(
            matches!(answer, Err(AccountError::Transient(_))),
            "{answer:?}"
        );
        if fastest < Duration::from_secs(3) {
            break;
        }
    }
    assert!(
        fastest < Duration::from_secs(3),
        "the request ran {fastest:?}, past its deadline"
    );
    held.abort();

    // Control: an answering stand-in.
    let subject = subject().await;
    cx.deadline = Instant::now() + Duration::from_mins(1);
    assert_eq!(
        subject
            .account
            .list(&cx, kinds::SERVER, None)
            .await
            .unwrap()
            .objects
            .len(),
        2
    );
}

#[tokio::test]
async fn an_answer_over_the_size_cap_is_refused_not_read() {
    let stand_in = RecordingStandIn::start(Vec::new()).await.unwrap();
    let huge = "x".repeat(ever_one_outbound::DEFAULT_BODY_CAP + 1);
    stand_in.answer(Recording::get(
        "/v2/domains",
        "page=1&per_page=2",
        Value::String(huge),
    ));
    stand_in.answer(Recording::get(
        "/v2/volumes",
        "page=1&per_page=2",
        json!({ "volumes": [], "links": {} }),
    ));
    let cloud = DigitalOcean::new(stand_in.url(), "ubuntu-24-04-x64", 2, None).unwrap();
    let token = Credentials::Token("t".into());
    assert!(matches!(
        cloud.list(&token, kinds::ZONE, None).await,
        Err(CloudError::Invalid(why)) if why.contains("larger than")
    ));
    // Control: a small answer reads.
    assert_eq!(
        cloud
            .list(&token, kinds::VOLUME, None)
            .await
            .unwrap()
            .objects,
        Vec::<ever_one_cloud_api::inventory::CloudObject>::new()
    );
    assert!(cloud.inventory().is_some());
}

/// Spec 081 review S3, on recorded answers: a 200 whose JSON has no list under the kind's key
/// (a maintenance body), or is not an object, is `Invalid`, so the kind fails and keeps its
/// earlier items; a `next` link with no usable page number is `Invalid`, not the end. An explicit
/// `null` list is empty. Control: a real empty list is still empty.
#[tokio::test]
async fn a_malformed_listing_fails_the_kind_instead_of_emptying_it() {
    let stand_in = RecordingStandIn::start(Vec::new()).await.unwrap();
    let answer = |path: &str, body: Value| {
        stand_in.answer(Recording::get(path, "page=1&per_page=2", body));
    };
    answer(
        "/v2/droplets",
        json!({ "id": "service_unavailable", "message": "down for maintenance" }),
    );
    answer("/v2/volumes", Value::String("down for maintenance".into()));
    answer(
        "/v2/firewalls",
        json!({ "firewalls": [ { "id": "bb4b2611-3d72-467b-8602-280330ecd65c", "name": "web" } ],
                "links": { "pages": { "next": "https://api.digitalocean.com/v2/firewalls?per_page=2" } } }),
    );
    answer(
        "/v2/reserved_ips",
        json!({ "reserved_ips": null, "links": {}, "meta": { "total": 0 } }),
    );
    answer(
        "/v2/load_balancers",
        json!({ "load_balancers": [], "links": {}, "meta": { "total": 0 } }),
    );
    let cloud = DigitalOcean::new(stand_in.url(), "ubuntu-24-04-x64", 2, None).unwrap();
    let token = Credentials::Token("t".into());
    for kind in [kinds::SERVER, kinds::VOLUME, kinds::FIREWALL] {
        let listed = cloud.list(&token, kind, None).await;
        assert!(
            matches!(listed, Err(CloudError::Invalid(_))),
            "{kind}: {listed:?}"
        );
    }
    assert_eq!(
        cloud
            .list(&token, kinds::ADDRESS, None)
            .await
            .unwrap()
            .objects,
        Vec::<ever_one_cloud_api::inventory::CloudObject>::new()
    );
    // Control: a real empty list.
    let empty = cloud.list(&token, kinds::BALANCER, None).await.unwrap();
    assert!(empty.objects.is_empty() && empty.next.is_none());
    // Through the account provider, the kind's failure is the contract's `Invalid`.
    let account = account_provider(Arc::new(cloud)).unwrap();
    let credential = Credential::new().with("token", "t");
    let cx = AccountCx {
        workspace: WorkspaceId::new(),
        connection: "acc_1",
        credential: &credential,
        deadline: Instant::now() + Duration::from_mins(1),
    };
    assert!(matches!(
        account.list(&cx, kinds::SERVER, None).await,
        Err(AccountError::Invalid(_))
    ));
    assert!(stand_in.requests().iter().all(|r| r.method == "GET"));
}

/// Zones are listed ten a page at most (each carries its whole zone file),
/// the other kinds at the configured size. Control: a configured size under ten is kept.
#[tokio::test]
async fn zones_are_listed_in_smaller_pages() {
    let stand_in = RecordingStandIn::start(Vec::new()).await.unwrap();
    stand_in.answer(Recording::get(
        "/v2/domains",
        "page=1&per_page=10",
        json!({ "domains": [], "links": {} }),
    ));
    stand_in.answer(Recording::get(
        "/v2/droplets",
        "page=1&per_page=100",
        json!({ "droplets": [], "links": {} }),
    ));
    let cloud = DigitalOcean::new(stand_in.url(), "ubuntu-24-04-x64", 100, None).unwrap();
    let token = Credentials::Token("t".into());
    cloud.list(&token, kinds::ZONE, None).await.unwrap();
    cloud.list(&token, kinds::SERVER, None).await.unwrap();
    let queries: Vec<(String, String)> = stand_in
        .requests()
        .iter()
        .map(|r| (r.path.clone(), r.query.clone()))
        .collect();
    assert_eq!(
        queries,
        [
            ("/v2/domains".to_owned(), "page=1&per_page=10".to_owned()),
            ("/v2/droplets".to_owned(), "page=1&per_page=100".to_owned()),
        ]
    );
    // Control: the recorded answers' size of two is kept for zones too.
    let subject = subject().await;
    let credential = Credential::new().with("token", GOOD);
    let cx = AccountCx {
        workspace: subject.workspace,
        connection: "acc_1",
        credential: &credential,
        deadline: Instant::now() + Duration::from_mins(1),
    };
    subject.account.list(&cx, kinds::ZONE, None).await.unwrap();
    assert!(
        subject
            .stand_in
            .requests()
            .iter()
            .any(|r| r.path == "/v2/domains" && r.query == "page=1&per_page=2")
    );
}
