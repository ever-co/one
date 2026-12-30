//! A loopback-only Workers API plus a bound lender and recording ledger.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use ever_app_package::{
    PackageBuild, PackageFile, PackageForm, PackageInput, WrittenPackage, write_package,
};
use ever_one_account_api::{Credential, CredentialLender, Lend, LendError, LendPurpose, Lent};
use ever_one_core::{Principal, WorkspaceId};
use ever_one_edge_cloud_api::{
    EdgeControl, EdgeSession, EdgeUse, Fence, Operation, Package, Phase, ProviderError as Error,
    UploadPlan,
};
use serde_json::{Value, json};

use crate::Cloudflare;

const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";
const DEPLOYMENT: &str = "33333333-aaaa-bbbb-cccc-abcdef012345";
const SERVING: &str = "11111111-aaaa-bbbb-cccc-abcdef012345";
const ROUTER: &str = "22222222-aaaa-bbbb-cccc-abcdef012345";
pub(super) const VERSION: &str = "44444444-aaaa-bbbb-cccc-abcdef012345";

pub(super) fn package(worker: bool, bytes: &[u8]) -> WrittenPackage {
    build(worker, !worker, bytes)
}

pub(super) fn build(worker: bool, assets: bool, bytes: &[u8]) -> WrittenPackage {
    let (form, runtime) = if worker && assets {
        (
            PackageForm::Worker,
            "worker\n    worker:\n      entry: dist/index.js\n      compatibilityDate: '2025-04-01'\n      nodeCompatibility: false\n      assets:\n        dir: public\n        notFound: index",
        )
    } else if worker {
        (
            PackageForm::Worker,
            "worker\n    worker:\n      entry: dist/index.js\n      compatibilityDate: '2025-04-01'",
        )
    } else {
        (
            PackageForm::Static,
            "static\n    static:\n      dir: public\n      notFound: 404",
        )
    };
    let spec = format!(
        "version: 2\nkind: app\nname: paper\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: {runtime}\n"
    );
    write_package(PackageInput {
        name: "paper",
        version: "1.0.0",
        form,
        spec: spec.as_bytes(),
        build: PackageBuild {
            strategy: "prebuilt".into(),
            ..PackageBuild::default()
        },
        worker: if worker {
            vec![PackageFile::new("index.js", bytes)]
        } else {
            vec![]
        },
        assets: if assets {
            vec![
                PackageFile::new("index.html", bytes),
                PackageFile::new("nested/app.css", b"body{}"),
            ]
        } else {
            vec![]
        },
        commit: Some(&"a".repeat(40)),
        marks: vec![],
        migrations: vec![],
        image: None,
        tools: None,
    })
    .unwrap()
}

pub(super) fn parts(w: &WrittenPackage) -> Package<'_> {
    Package {
        manifest: &w.manifest,
        blobs: &w.blobs,
    }
}

pub(super) fn plan(w: &WrittenPackage) -> UploadPlan {
    UploadPlan {
        workspace: WorkspaceId::new(),
        connection: "acc_1".into(),
        provider: "cloudflare".into(),
        account: ACCOUNT.into(),
        target: "tgt_1".into(),
        region: ever_one_edge_cloud_api::Region::Eu,
        resource: "res_1".into(),
        environment: "production".into(),
        script: "paper".into(),
        gateway: "gate".into(),
        binding: "APP_1".into(),
        gateway_version: ROUTER.into(),
        deployment: DEPLOYMENT.into(),
        version: SERVING.into(),
        rollback: format!("sha256:{}", "a".repeat(64)),
        ledger: 3,
        settings: format!("sha256:{}", "c".repeat(64)),
        release: format!("sha256:{}", "d".repeat(64)),
        publisher: format!("sha256:{}", "e".repeat(64)),
        report: format!("sha256:{}", "b".repeat(64)),
        document: w.head.config.spec.clone(),
        package: w.head.digest.clone(),
        max_assets: 20,
        max_asset_bytes: 4096,
        max_code_bytes: 4096,
        created: 100,
        rollout: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Case {
    Ok,
    Off,
    Public,
    Preview,
    UnknownVisibility,
    Domain,
    Stale,
    NoBinding,
    LostLease,
    ShortLease,
    Expired,
    BadHashes,
    LostReply,
    Cached,
    BadBatch,
    UnexpectedBinding,
    LiveSecret,
    WithAssets,
    PublicAfter,
    InexactStage,
    ForeignDeployment,
    StaleGateway,
    FullTraffic,
    DirectResponse,
    VersionResponse,
    VersionRedirect,
    AliasConflict,
    ForeignSubdomain,
    DelayedLog,
    WrongAccountLog,
    ReplayLog,
    AmbiguousLog,
    StaleLog,
    CustomLog,
    PreviewLog,
    TruncatedLog,
    WrongStatusLog,
    WrongPathLog,
    WrongScriptLog,
    MissingVersionLog,
    DuplicateMarker,
    UnprovenStage,
    StaleStage,
    LostStage,
    LostActivation,
    PreviewAfterSwitch,
    UnprovenLive,
    RateLimit,
    Redirect,
    Denied,
    WrongAccount,
    InvalidResponse,
    Missing,
    Unavailable,
}

#[derive(Default)]
pub(super) struct Log {
    pub(super) posts: Vec<(String, String)>,
    pub(super) reads: usize,
    pub(super) borrowed: usize,
    pub(super) outside: Vec<String>,
    pub(super) blocked: i64,
    pub(super) phases: Vec<Phase>,
}

#[derive(Clone)]
pub(super) struct World {
    case: Case,
    hash: String,
    pub(super) log: Arc<Mutex<Log>>,
}

#[async_trait]
impl Lend for World {
    async fn lend(
        &self,
        borrower: &'static str,
        _: &Principal,
        _: WorkspaceId,
        connection: &str,
        purpose: LendPurpose,
    ) -> Result<Lent, LendError> {
        assert_eq!(
            (borrower, connection, purpose),
            ("edge-cloud", "acc_1", LendPurpose::EdgeCloud)
        );
        self.log.lock().unwrap().borrowed += 1;
        let account = if self.case == Case::WrongAccount {
            "other"
        } else {
            ACCOUNT
        };
        Ok(Lent::new(
            "cloudflare",
            account,
            Credential::new().with("token", "fixture-account"),
        ))
    }
}

#[async_trait]
impl EdgeControl for World {
    async fn resume(
        &mut self,
        _: &Principal,
        _: &UploadPlan,
        _: &str,
    ) -> Result<ever_one_edge_cloud_api::TrafficRecovery, Error> {
        use ever_one_edge_cloud_api::TrafficRecovery;
        let log = self.log.lock().unwrap();
        if log.phases.contains(&Phase::Before(Operation::Activate)) {
            let staged = log
                .phases
                .iter()
                .find_map(|p| match p {
                    Phase::Probe(Operation::Stage, d) => Some(d.clone()),
                    _ => None,
                })
                .unwrap();
            Ok(TrafficRecovery::Activating(staged))
        } else {
            assert!(log.phases.contains(&Phase::Before(Operation::Stage)));
            Ok(TrafficRecovery::Staging(VERSION.into()))
        }
    }

    async fn check(
        &self,
        _: &Principal,
        _: &UploadPlan,
        usage: EdgeUse<'_>,
        phase: Phase,
    ) -> Result<Fence, Error> {
        if let EdgeUse::Write(program) = usage
            && program != "run"
        {
            return Err(Error::Unauthorized);
        }
        let mut log = self.log.lock().unwrap();
        if phase == Phase::Before(Operation::Version) && log.phases.contains(&phase) {
            return Err(Error::Conflict("version already reserved"));
        }
        let lost = self.case == Case::LostLease && matches!(phase, Phase::After(_));
        let failed_probe = matches!(
            (&phase, self.case),
            (
                Phase::Probe(Operation::Stage, _) | Phase::Recheck(Operation::Stage, _),
                Case::UnprovenStage
            ) | (
                Phase::Probe(Operation::Activate, _) | Phase::Recheck(Operation::Activate, _),
                Case::UnprovenLive
            )
        );
        log.phases.push(phase);
        if failed_probe {
            return Err(Error::Conflict("private proof failed"));
        }
        Ok(Fence {
            approved: self.hash.clone(),
            now: if self.case == Case::Expired {
                86_500
            } else {
                100
            },
            until: if self.case == Case::ShortLease {
                159
            } else {
                220
            },
            generation: if lost { 8 } else { 7 },
        })
    }

    async fn block(&self, _: &UploadPlan, until: i64) -> Result<(), Error> {
        self.log.lock().unwrap().blocked = until;
        Ok(())
    }
}

pub(super) struct Fixture {
    pub(super) world: Arc<World>,
    provider: Cloudflare,
    lender: CredentialLender,
    actor: Principal,
    task: tokio::task::JoinHandle<()>,
}

impl Fixture {
    pub(super) async fn new(plan: &UploadPlan, case: Case) -> Self {
        let world = Arc::new(World {
            case,
            hash: plan.hash().unwrap(),
            log: Arc::default(),
        });
        let lender = CredentialLender::new();
        if case != Case::Off {
            lender.install(world.clone()).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/client/v4", listener.local_addr().unwrap());
        let provider = Cloudflare::client(&base).unwrap();
        let app = Router::new().fallback(answer).with_state(world.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            world,
            provider,
            lender: lender.bound_to("edge-cloud").unwrap(),
            actor: Principal::System,
            task,
        }
    }

    pub(super) fn ledger(
        &self,
        p: &UploadPlan,
        db: &str,
    ) -> ever_one_edge_cloud_api::AccountLedger {
        use ever_one_edge_cloud_api::{AccountLedger, LedgerAccount};
        let scope = LedgerAccount {
            workspace: p.workspace,
            account: p.account.clone(),
            connection: p.connection.clone(),
            target: p.target.clone(),
            database: db.into(),
        };
        AccountLedger::new(
            scope,
            Arc::new(Cloudflare::client(&self.provider.base).unwrap()),
            self.lender.clone(),
        )
    }

    pub(super) async fn session<'a>(
        &'a self,
        plan: &'a UploadPlan,
        usage: EdgeUse<'a>,
    ) -> Result<EdgeSession<'a>, Error> {
        EdgeSession::open(
            &self.provider,
            &self.lender,
            &self.actor,
            &*self.world,
            plan,
            usage,
        )
        .await
    }

    pub(super) async fn recover(&self, plan: &UploadPlan) -> Result<String, Error> {
        EdgeSession::recover_traffic(
            &self.provider,
            &self.lender,
            &self.actor,
            &mut self.world.as_ref().clone(),
            plan,
            "run",
        )
        .await
        .map(|d| d.version)
    }

    pub(super) async fn upload(
        &self,
        plan: &UploadPlan,
        w: &WrittenPackage,
    ) -> Result<String, Error> {
        self.session(plan, EdgeUse::Write("run"))
            .await?
            .code_upload(parts(w))
            .await
            .map(|u| u.version)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn deployment(id: &str, version: &str) -> Value {
    json!({"deployments":[{"id":id,"strategy":"percentage","versions":[{"percentage":100,"version_id":version}]}]})
}

fn register(case: Case, body: &[u8]) -> Value {
    let data: Value = serde_json::from_slice(body).unwrap();
    let hashes = &data["manifest"];
    let one = &hashes["/index.html"]["hash"];
    let two = &hashes["/nested/app.css"]["hash"];
    assert_eq!(one.as_str().unwrap().len(), 32);
    assert_ne!(one, two);
    match case {
        Case::BadHashes => json!({"jwt":"fixture-upload","buckets":[[one],["outside"]]}),
        Case::Cached => json!({"jwt":"fixture-complete","buckets":[]}),
        _ => json!({"jwt":"fixture-upload","buckets":[[one],[two]]}),
    }
}

fn version(id: &str, case: Case) -> Value {
    let bindings = match (id, case) {
        (SERVING, Case::LiveSecret) | (VERSION, Case::UnexpectedBinding) => {
            json!([{"type":"secret_text","name":"API_KEY"}])
        }
        (VERSION, Case::WithAssets) => json!([{"type":"assets","name":"ASSETS"}]),
        _ => json!([]),
    };
    json!({"id":id,"resources":{"bindings":bindings}})
}

fn deployment_response(
    world: &World,
    log: &Log,
    method: &Method,
    headers: &HeaderMap,
) -> Option<Value> {
    let case = world.case;
    let deployments: Vec<_> = log
        .posts
        .iter()
        .filter(|(p, _)| p == "scripts/paper/deployments")
        .collect();
    let count = deployments.len();
    if count == 0 {
        return Some(deployment(
            DEPLOYMENT,
            if case == Case::Stale {
                VERSION
            } else {
                SERVING
            },
        ));
    }
    if method == Method::POST
        && matches!(
            (case, count),
            (Case::LostStage, 1) | (Case::LostActivation, 2)
        )
    {
        return None;
    }
    let mut receipt: Value = serde_json::from_str(&deployments[count - 1].1).unwrap();
    receipt["id"] = json!(if count == 1 {
        "55555555-aaaa-bbbb-cccc-abcdef012345"
    } else {
        "66666666-aaaa-bbbb-cccc-abcdef012345"
    });
    assert_eq!(receipt["annotations"]["workers/message"], world.hash);
    Some(if method == Method::POST {
        assert_eq!(headers["content-type"], "application/json");
        receipt
    } else {
        if case == Case::ForeignDeployment {
            receipt["annotations"]["workers/message"] = json!("foreign");
        }
        if case == Case::InexactStage {
            receipt["versions"][1]["percentage"] = json!(1);
        }
        if case == Case::StaleStage
            && log
                .phases
                .iter()
                .any(|p| matches!(p, Phase::Probe(Operation::Stage, _)))
        {
            receipt["id"] = json!(DEPLOYMENT);
        }
        json!({"deployments":[receipt]})
    })
}

fn outside(case: Case, address: &str, headers: &HeaderMap, log: &mut Log) -> Response {
    for key in [
        "authorization",
        "cookie",
        "x-ever-identity",
        "x-ever-probe-id",
        "cloudflare-workers-version-overrides",
    ] {
        assert!(headers.get(key).is_none());
    }
    log.outside.push(address.to_owned());
    match (case, address) {
        (Case::DirectResponse, "paper.sandbox.workers.dev/health")
        | (Case::VersionResponse, "44444444-paper.sandbox.workers.dev/") => {
            StatusCode::OK.into_response()
        }
        (Case::VersionRedirect, "44444444-paper.sandbox.workers.dev/health") => (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "/client/v4/outside/followed")],
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn record(log: &mut Log, path: &str, method: &Method, headers: &HeaderMap, body: &[u8]) {
    let bucket = path == "assets/upload?base64=true";
    assert_eq!(
        headers["authorization"],
        if bucket {
            "Bearer fixture-upload"
        } else {
            "Bearer fixture-account"
        }
    );
    let text = std::str::from_utf8(body).unwrap();
    assert!(!text.contains("fixture-account"));
    if *method == Method::POST {
        log.posts.push((path.to_owned(), text.to_owned()));
    } else {
        assert_eq!(*method, Method::GET);
        log.reads += 1;
    }
}

fn endpoint(uri: &Uri) -> &str {
    let path = uri
        .path_and_query()
        .unwrap()
        .as_str()
        .strip_prefix(&format!("/client/v4/accounts/{ACCOUNT}/"))
        .unwrap();
    path.strip_prefix("workers/").unwrap_or(path)
}

async fn answer(
    State(world): State<Arc<World>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut log = world.log.lock().unwrap();
    if let Some(address) = uri.path().strip_prefix("/client/v4/outside/") {
        assert_eq!(method, Method::GET);
        assert!(body.is_empty() && uri.query().is_none());
        return outside(world.case, address, &headers, &mut log);
    }
    let path = endpoint(&uri);
    record(&mut log, path, &method, &headers, &body);
    let case = world.case;
    match case {
        Case::RateLimit => {
            return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "73")]).into_response();
        }
        Case::Denied => return (StatusCode::FORBIDDEN, "fixture-account").into_response(),
        Case::Redirect => {
            return (StatusCode::TEMPORARY_REDIRECT, [("location", "/never")]).into_response();
        }
        Case::Missing => return StatusCode::NOT_FOUND.into_response(),
        Case::Unavailable => return StatusCode::BAD_GATEWAY.into_response(),
        Case::InvalidResponse => {
            return Json(json!({"success":false,"errors":[{"message":"fixture-account"}]}))
                .into_response();
        }
        _ => {}
    }
    let mut status = StatusCode::OK;
    let result = match path {
        "observability/telemetry/query" => super::invocation::reply(case, &body, ACCOUNT, SERVING),
        p if p == format!("d1/database/{VERSION}/query") => super::ledger::reply(case, &body),
        "scripts/paper/subdomain"
            if case == Case::PreviewAfterSwitch
                && log
                    .posts
                    .iter()
                    .filter(|(p, _)| p == "scripts/paper/deployments")
                    .count()
                    == 2 =>
        {
            json!({"enabled":false,"previews_enabled":true})
        }
        "subdomain" if case == Case::ForeignSubdomain => json!({"subdomain":"bad.host/other"}),
        "subdomain" => json!({"subdomain":"sandbox"}),
        "scripts/paper/subdomain" if case == Case::AliasConflict => {
            json!({"enabled":false,"previews_enabled":false,"preview_url_suffix":"-other.sandbox.workers.dev"})
        }
        "scripts/paper/subdomain" if case == Case::UnknownVisibility => json!({"enabled":false}),
        "scripts/paper/subdomain" => {
            json!({"enabled":case == Case::Public || (case == Case::PublicAfter && !log.posts.is_empty()),"previews_enabled":case == Case::Preview})
        }
        "domains?service=paper" if case == Case::Domain => json!([{"service":"paper"}]),
        "domains?service=paper" => json!([]),
        "scripts/paper/deployments"
            if log
                .posts
                .iter()
                .any(|(path, _)| path == "observability/telemetry/query") =>
        {
            super::invocation::current(case, &world.hash, SERVING)
        }
        "scripts/gate/deployments" if case == Case::StaleGateway => deployment(DEPLOYMENT, SERVING),
        "scripts/paper/deployments" => match deployment_response(&world, &log, &method, &headers) {
            Some(result) => result,
            None => return StatusCode::BAD_GATEWAY.into_response(),
        },
        "scripts/gate/deployments" => deployment(DEPLOYMENT, ROUTER),
        p if p == format!("scripts/paper/versions/{SERVING}") => version(SERVING, case),
        p if p == format!("scripts/gate/versions/{ROUTER}") => {
            json!({"id":ROUTER,"resources":{"bindings":[{"type":"service","name":"APP_1","service": if case == Case::NoBinding {"other"} else {"paper"}}]}})
        }
        "scripts/paper/assets-upload-session" => register(case, &body),
        "assets/upload?base64=true" if log.posts.len() == 2 => {
            status = StatusCode::ACCEPTED;
            json!({})
        }
        "assets/upload?base64=true" => {
            status = StatusCode::CREATED;
            if case == Case::BadBatch {
                json!({})
            } else {
                json!({"jwt":"fixture-complete"})
            }
        }
        "scripts/paper/versions" if case == Case::LostReply => {
            return StatusCode::GATEWAY_TIMEOUT.into_response();
        }
        "scripts/paper/versions" => json!({"id":VERSION}),
        p if p == format!("scripts/paper/versions/{VERSION}") => version(VERSION, case),
        _ => panic!("unexpected provider request: {path}"),
    };
    (
        status,
        Json(json!({"success":true,"errors":null,"result":result})),
    )
        .into_response()
}
