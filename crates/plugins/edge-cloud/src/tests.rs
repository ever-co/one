//! Control-plane integration tests with isolated PostgreSQL and a customer ledger.

#![allow(clippy::unwrap_used, reason = "Assertions over isolated fixtures")]

mod binding;
mod traffic;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ever_one_account_api::{Credential, CredentialLender, Lend, LendError, LendPurpose, Lent};
use ever_one_core::{AccountId, Authorizer, OneError, Principal, SessionId, WorkspaceId};
use ever_one_edge_cloud_api::{
    Call, EdgeCloudProvider, EdgeControl, EdgeSession, EdgeUse, Operation, Package, Phase,
    ProviderError as Error, Region, UploadPlan, Uploaded,
};
use sqlx::{PgPool, SqlitePool, postgres::PgConnectOptions};
use ulid::Ulid;

use super::{
    Authority, Controller, CustomerLedger, Evidence, LedgerCall, MIGRATIONS, Outcome, Reading,
    Services, Subject, VerifiedRelease,
};

const WRITE: EdgeUse<'_> = EdgeUse::Write("deployment-1");

fn digest(ch: char) -> String {
    format!("sha256:{}", ch.to_string().repeat(64))
}

fn signed(url: &str, version: &str) -> ever_one_app_release::Authenticated {
    use ever_app_package::{PackageBuild, PackageFile, PackageForm, PackageInput, write_package};
    use ever_one_app_release::{Source, seal, verify};
    use ever_one_crypto::ecdsa;
    let (key, pem) = ecdsa::generate_p256().unwrap();
    let w = write_package(PackageInput {
        name: "paper",
        version,
        form: PackageForm::Static,
        commit: Some("0123456789abcdef0123456789abcdef01234567"),
        build: PackageBuild { strategy: "prebuilt".into(), ..PackageBuild::default() },
        spec: b"kind: app\nname: paper\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n",
        worker: vec![], assets: vec![PackageFile::new("index.html", version.as_bytes())],
        marks: vec![], migrations: vec![], image: None, tools: None,
    }).unwrap();
    let signed = seal(&w, url, version, None, &key).unwrap();
    verify(&Source::parse(url).unwrap(), Some(version), &signed, &pem).unwrap()
}

const PAPER: &str = "https://github.com/acme/paper";

#[test]
fn previous_artifact_must_be_a_distinct_release_from_the_same_source() {
    let candidate = signed(PAPER, "2.0.0");
    let other = signed("https://github.com/different/paper", "1.0.0");
    assert!(VerifiedRelease::pair(&candidate, &other).is_err());
    assert!(VerifiedRelease::pair(&candidate, &candidate).is_err());
    let retained = signed(PAPER, "1.0.0");
    assert!(VerifiedRelease::pair(&candidate, &retained).is_ok());
}

struct World {
    artifact: ever_one_app_release::Authenticated,
    facts: Mutex<Evidence>,
    failure: Mutex<Option<traffic::Fault>>,
    binding: std::sync::OnceLock<crate::GatewayObserver>,
    changes: Mutex<Vec<(Operation, ever_one_edge_cloud_api::Deployment)>>,
    checks: Mutex<Vec<Operation>>,
    reads: Mutex<Vec<String>>,
    customer: SqlitePool,
    subject: Subject,
    person: Principal,
}

#[async_trait]
impl Authority for World {
    async fn current(&self, subject: &Subject) -> Result<Evidence, Error> {
        if subject.release_id != self.subject.release_id {
            return Err(Error::NotFound);
        }
        Ok(self.facts.lock().unwrap().clone())
    }
    fn private_probe(&self) -> Option<&dyn super::PrivateProbe> {
        if *self.failure.lock().unwrap() == Some(traffic::Fault::Missing) {
            None
        } else if let Some(binding) = self.binding.get() {
            Some(binding)
        } else {
            Some(self)
        }
    }

    async fn running(
        &self,
        program: &str,
        actor: &Principal,
        _: &Subject,
        _: &str,
    ) -> Result<(), Error> {
        if program == "deployment-1" && *actor == self.person {
            Ok(())
        } else {
            Err(Error::Unauthorized)
        }
    }
}

#[async_trait]
impl Authorizer for World {
    async fn authorize(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> ever_one_core::Result<()> {
        assert_eq!(permission, "edge-cloud:deploy");
        if principal.account() == self.person.account() && workspace == self.subject.workspace {
            Ok(())
        } else {
            Err(OneError::Forbidden(permission.into()))
        }
    }
}

#[async_trait]
impl CustomerLedger for World {
    async fn execute(&self, call: LedgerCall<'_>) -> Result<Option<Reading>, Error> {
        assert_eq!(call.account, self.facts.lock().unwrap().plan.account);
        assert_eq!(call.target, self.subject.target);
        // The customer's clock advances independently of the test host. In
        // particular a host adjustment must not make a new plan future-dated.
        if call.statement == ever_one_edge_cloud_api::LedgerStatement::Settle
            && *self.failure.lock().unwrap() == Some(traffic::Fault::BeforeSettlement)
        {
            return Err(Error::Unavailable);
        }
        let lose_reply = call.statement == ever_one_edge_cloud_api::LedgerStatement::Settle
            && *self.failure.lock().unwrap() == Some(traffic::Fault::LostSettlement);
        let statement = call.statement.sql().replace(
            "unixepoch()",
            "unixepoch((SELECT stamp FROM test_clock),'unixepoch')",
        );
        let mut query = sqlx::query_as::<_, (i64, i64, i64)>(sqlx::AssertSqlSafe(statement));
        for arg in call.args {
            query = query.bind(arg);
        }
        let result =
            query
                .fetch_optional(&self.customer)
                .await
                .unwrap()
                .map(|(now, fence, until)| Reading {
                    now,
                    generation: u64::try_from(fence).unwrap(),
                    until,
                });
        if lose_reply && result.is_some() {
            return Err(Error::Unavailable);
        }
        Ok(result)
    }
}

#[async_trait]
impl Lend for World {
    async fn lend(
        &self,
        borrower: &'static str,
        principal: &Principal,
        ws: WorkspaceId,
        connection: &str,
        purpose: LendPurpose,
    ) -> Result<Lent, LendError> {
        assert_eq!(ws, self.subject.workspace);
        assert_eq!(*principal, self.person);
        assert_eq!(
            (borrower, connection, purpose),
            ("edge-cloud", "acc", LendPurpose::EdgeCloud)
        );
        Ok(Lent::new(
            "fake",
            self.facts.lock().unwrap().plan.account.clone(),
            Credential::new(),
        ))
    }
}

#[async_trait]
impl EdgeCloudProvider for World {
    fn id(&self) -> &'static str {
        "fake"
    }
    async fn preflight(&self, call: &Call<'_>, _: Package<'_>) -> Result<(), Error> {
        call.check(Phase::Before(Operation::Read)).await
    }
    async fn observe_traffic(
        &self,
        call: &Call<'_>,
        op: Operation,
        version: &str,
    ) -> Result<ever_one_edge_cloud_api::Deployment, Error> {
        call.check(Phase::Before(Operation::Read)).await?;
        self.changes
            .lock()
            .unwrap()
            .last()
            .filter(|(phase, d)| *phase == op && d.version == version)
            .map(|(_, d)| d.clone())
            .ok_or(Error::NotFound)
    }
    async fn stage(
        &self,
        call: &Call<'_>,
        version: &str,
    ) -> Result<ever_one_edge_cloud_api::Deployment, Error> {
        let id = if self.binding.get().is_some() {
            binding::STAGE
        } else {
            "staged"
        };
        traffic::switch(self, call, Operation::Stage, version, id).await
    }
    async fn activate(
        &self,
        call: &Call<'_>,
        staged: &ever_one_edge_cloud_api::Deployment,
    ) -> Result<ever_one_edge_cloud_api::Deployment, Error> {
        let id = if self.binding.get().is_some() {
            binding::LIVE
        } else {
            "live"
        };
        traffic::switch(self, call, Operation::Activate, &staged.version, id).await
    }
    async fn code_upload(&self, call: &Call<'_>, pkg: Package<'_>) -> Result<Uploaded, Error> {
        self.preflight(call, pkg).await?;
        call.check(Phase::Before(Operation::Version)).await?;
        call.check(Phase::After(Operation::Version)).await?;
        self.preflight(call, pkg).await?;
        Ok(Uploaded {
            version: if self.binding.get().is_some() {
                binding::VERSION
            } else {
                "new-version"
            }
            .into(),
        })
    }
}

async fn customer() -> SqlitePool {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
        CREATE TABLE test_clock(stamp INTEGER NOT NULL);
        INSERT INTO test_clock VALUES(unixepoch());
        INSERT INTO meta VALUES('control_plane','one');
        CREATE TABLE records(target,app,environment,kind,state,name,provider_id,version,settings_hash,release,region);
        INSERT INTO records VALUES('target','resource','production','script','owned','paper','paper',1,NULL,'old','eu');
        INSERT INTO records VALUES('target',NULL,NULL,'gateway','owned','gate','gate',1,NULL,NULL,NULL);
        CREATE TABLE leases(scope TEXT PRIMARY KEY,holder TEXT,person TEXT,place TEXT,reason TEXT,until INTEGER,fence INTEGER)")
        .execute(&db).await.unwrap();
    sqlx::query("UPDATE records SET settings_hash=?1 WHERE kind='script'")
        .bind(digest('a'))
        .execute(&db)
        .await
        .unwrap();
    db
}

async fn postgres() -> PgPool {
    let path = std::env::var("ONE_EDGE_TEST_SOCKET").unwrap();
    assert!(std::path::Path::new(&path).is_absolute());
    let options = PgConnectOptions::new()
        .socket(&path)
        .port(5432)
        .database("postgres")
        .username(&std::env::var("USER").unwrap());
    let pool = PgPool::connect_with(options).await.unwrap();
    ever_one_db::apply(&pool, &MIGRATIONS).await.unwrap();
    pool
}

async fn setup() -> (Arc<World>, Controller) {
    let workspace = WorkspaceId::new();
    let account = Ulid::new().to_string();
    let customer = customer().await;
    let now = sqlx::query_scalar("SELECT stamp FROM test_clock")
        .fetch_one(&customer)
        .await
        .unwrap();
    let artifact = signed(PAPER, "2.0.0");
    let verified = VerifiedRelease::pair(&artifact, &signed(PAPER, "1.0.0")).unwrap();
    let plan = UploadPlan {
        workspace,
        connection: "acc".into(),
        provider: "fake".into(),
        account,
        target: "target".into(),
        region: Region::Eu,
        resource: "resource".into(),
        environment: "production".into(),
        script: "paper".into(),
        gateway: "gate".into(),
        binding: "APP1".into(),
        gateway_version: "latest".into(),
        deployment: "old-deployment".into(),
        version: "old-version".into(),
        rollback: verified.retained.clone(),
        ledger: 1,
        settings: digest('a'),
        release: verified.envelope.clone(),
        publisher: verified.publisher.clone(),
        report: digest('e'),
        document: verified.document.clone(),
        package: verified.manifest.clone(),
        max_assets: 20,
        max_asset_bytes: 4096,
        max_code_bytes: 4096,
        created: 0,
        rollout: None,
    };
    let subject = Subject {
        workspace,
        target: plan.target.clone(),
        resource: plan.resource.clone(),
        environment: plan.environment.clone(),
        release_id: "release-1".into(),
    };
    let world = Arc::new(World {
        artifact,
        failure: Mutex::default(),
        binding: std::sync::OnceLock::new(),
        changes: Mutex::default(),
        checks: Mutex::default(),
        reads: Mutex::default(),
        facts: Mutex::new(Evidence {
            plan,
            previous_release: "old".into(),
            verified,
            ready: true,
            private: true,
            checked_at: now,
        }),
        customer,
        subject,
        person: Principal::Account {
            account: AccountId::new(),
            session: SessionId::new(),
        },
    });
    let ctl = world.controller().await;
    (world, ctl)
}

impl World {
    async fn controller(self: &Arc<Self>) -> Controller {
        Controller::new(
            Services {
                pool: postgres().await,
                owner: self
                    .binding
                    .get()
                    .map_or_else(|| "one".into(), |b| b.owner.clone()),
                auth: self.clone(),
                authority: self.clone(),
                ledger: self.clone(),
                invocations: self.clone(),
            },
            self.subject.clone(),
        )
    }
    async fn approved(&self, c: &Controller) -> UploadPlan {
        let p = c.propose(&self.person).await.unwrap();
        c.approve(&self.person, &p).await.unwrap();
        p
    }
    async fn move_clock(&self, seconds: i64) {
        sqlx::query("UPDATE test_clock SET stamp=stamp+?1")
            .bind(seconds)
            .execute(&self.customer)
            .await
            .unwrap();
    }
    async fn expire(&self) {
        self.move_clock(121).await;
    }
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn approved_upload_has_a_durable_receipt_and_is_never_replayed() {
    let (w, c) = setup().await;
    let p = w.approved(&c).await;
    let hash = p.hash().unwrap();
    assert_eq!(c.outcome(&w.person, &hash).await.unwrap(), Outcome::NotSent);
    let lender = CredentialLender::new();
    lender.install(w.clone()).unwrap();
    let edge = lender.bound_to("edge-cloud").unwrap();
    let s = EdgeSession::open(&*w, &edge, &w.person, &c, &p, WRITE)
        .await
        .unwrap();
    s.code_upload(w.artifact.edge_package(&p).unwrap())
        .await
        .unwrap();
    let restart = w.controller().await;
    assert_eq!(
        restart.outcome(&w.person, &hash).await.unwrap(),
        Outcome::Uploaded("new-version".into())
    );
    w.expire().await;
    assert!(
        restart
            .check(&w.person, &p, WRITE, Phase::Open)
            .await
            .is_err()
    );
    assert!(restart.approve(&w.person, &p).await.is_err());
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn uncertain_upload_blocks_a_replay_even_under_a_different_plan() {
    let (w, c) = setup().await;
    let p = w.approved(&c).await;
    c.check(&w.person, &p, WRITE, Phase::Open).await.unwrap();
    c.check(&w.person, &p, WRITE, Phase::Before(Operation::Version))
        .await
        .unwrap();
    drop(c);
    w.expire().await;
    let restart = w.controller().await;
    assert_eq!(
        restart
            .outcome(&w.person, &p.hash().unwrap())
            .await
            .unwrap(),
        Outcome::Unknown
    );
    assert!(
        restart
            .check(&w.person, &p, WRITE, Phase::Open)
            .await
            .is_err()
    );
    w.facts.lock().unwrap().plan.package = digest('2');
    w.facts.lock().unwrap().verified.manifest = digest('2');
    let fresh = w.approved(&restart).await;
    assert!(
        restart
            .check(&w.person, &fresh, WRITE, Phase::Open)
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn account_fence_allows_a_single_writer_and_stops_a_stale_one() {
    let (w, c) = setup().await;
    let p = w.approved(&c).await;
    let contender = w.controller().await;
    let (left, right) = tokio::join!(
        c.check(&w.person, &p, WRITE, Phase::Open),
        contender.check(&w.person, &p, WRITE, Phase::Open)
    );
    assert_ne!(
        left.is_ok(),
        right.is_ok(),
        "{:?} / {:?}",
        left.as_ref().err(),
        right.as_ref().err()
    );
    let (first, old) = if let Ok(fence) = left {
        (&c, fence)
    } else {
        (&contender, right.unwrap())
    };
    w.expire().await;
    let replacement = w.controller().await;
    let new = replacement
        .check(&w.person, &p, WRITE, Phase::Open)
        .await
        .unwrap();
    assert!(new.generation > old.generation);
    assert!(
        first
            .check(&w.person, &p, WRITE, Phase::Before(Operation::Version))
            .await
            .is_err()
    );
    replacement
        .check(&w.person, &p, WRITE, Phase::Before(Operation::Version))
        .await
        .unwrap();
    w.expire().await;
    assert!(
        replacement
            .check(&w.person, &p, WRITE, Phase::After(Operation::Version))
            .await
            .is_err()
    );
    assert_eq!(
        replacement
            .outcome(&w.person, &p.hash().unwrap())
            .await
            .unwrap(),
        Outcome::Unknown
    );
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn approval_requires_the_right_person_and_current_facts() {
    let (w, c) = setup().await;
    let p = c.propose(&w.person).await.unwrap();
    let key = Principal::ApiKey {
        account: w.person.account().unwrap(),
        workspace: p.workspace,
        key: "key".into(),
        team_sso: false,
    };
    assert!(c.approve(&key, &p).await.is_err());
    assert!(c.approve(&Principal::System, &p).await.is_err());
    assert!(
        c.approve(
            &Principal::Account {
                account: AccountId::new(),
                session: SessionId::new()
            },
            &p
        )
        .await
        .is_err()
    );
    assert!(c.check(&w.person, &p, WRITE, Phase::Open).await.is_err());
    let mut changed = p.clone();
    changed.rollback = digest('4');
    assert!(c.approve(&w.person, &changed).await.is_err());
    w.facts.lock().unwrap().plan.publisher = digest('3');
    assert!(c.approve(&w.person, &p).await.is_err());
    w.facts.lock().unwrap().plan.publisher = p.publisher.clone();
    w.facts.lock().unwrap().private = false;
    assert!(c.approve(&w.person, &p).await.is_err());
    w.facts.lock().unwrap().private = true;
    c.approve(&w.person, &p).await.unwrap();
    assert!(
        c.check(&w.person, &p, EdgeUse::Write("not-running"), Phase::Open)
            .await
            .is_err()
    );
    w.facts.lock().unwrap().verified.retained = digest('0');
    assert!(c.check(&w.person, &p, WRITE, Phase::Open).await.is_err());
    w.facts.lock().unwrap().verified.retained = p.rollback.clone();
    sqlx::query("UPDATE records SET state='claimed' WHERE kind='script'")
        .execute(&w.customer)
        .await
        .unwrap();
    assert!(c.check(&w.person, &p, WRITE, Phase::Open).await.is_err());
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn time_going_back_stops_the_attempt_and_renewal_preserves_the_generation() {
    let (w, c) = setup().await;
    let p = w.approved(&c).await;
    w.move_clock(-3).await;
    assert!(c.check(&w.person, &p, WRITE, Phase::Open).await.is_err());
    w.move_clock(3).await;
    let first = c.check(&w.person, &p, WRITE, Phase::Open).await.unwrap();
    assert_eq!(first.until - first.now, 120);
    w.move_clock(30).await;
    let renewed = c
        .check(&w.person, &p, WRITE, Phase::Before(Operation::Read))
        .await
        .unwrap();
    assert_eq!(first.generation, renewed.generation);
    assert_eq!(renewed.until - first.until, 30);
    w.move_clock(86_400).await;
    assert!(
        c.check(&w.person, &p, WRITE, Phase::Before(Operation::Version))
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn no_lease_is_acquired_on_untrusted_ownership_or_stale_reports() {
    let (w, c) = setup().await;
    let p = w.approved(&c).await;
    let checked = w.facts.lock().unwrap().checked_at;
    w.facts.lock().unwrap().checked_at = checked - 86_400;
    assert!(c.check(&w.person, &p, WRITE, Phase::Open).await.is_err());
    w.facts.lock().unwrap().checked_at = checked;
    sqlx::query("UPDATE meta SET value='other' WHERE key='control_plane'")
        .execute(&w.customer)
        .await
        .unwrap();
    assert!(c.check(&w.person, &p, WRITE, Phase::Open).await.is_err());
    let leases: i64 = sqlx::query_scalar("SELECT count(*) FROM leases")
        .fetch_one(&w.customer)
        .await
        .unwrap();
    assert_eq!(leases, 0);
    sqlx::query("UPDATE meta SET value='one' WHERE key='control_plane'")
        .execute(&w.customer)
        .await
        .unwrap();
    c.check(&w.person, &p, WRITE, Phase::Open).await.unwrap();
    sqlx::query("UPDATE records SET version=version+1 WHERE kind='script'")
        .execute(&w.customer)
        .await
        .unwrap();
    assert!(
        c.check(&w.person, &p, WRITE, Phase::Before(Operation::Version))
            .await
            .is_err()
    );
    assert_eq!(
        c.outcome(&w.person, &p.hash().unwrap()).await.unwrap(),
        Outcome::NotSent
    );
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn call_limits_and_provider_waits_survive_restarts_and_cover_both_lanes() {
    let (w, c) = setup().await;
    let p = w.approved(&c).await;
    c.check(&w.person, &p, WRITE, Phase::Open).await.unwrap();
    c.charge(&p, WRITE, 399).await.unwrap();
    let restart = w.controller().await;
    assert!(matches!(
        restart.charge(&p, WRITE, 1).await,
        Err(Error::RateLimited(_))
    ));
    restart.charge(&p, EdgeUse::Read, 1).await.unwrap();
    let until = p.created + 180;
    c.block(&p, until).await.unwrap();
    c.block(&p, until - 30).await.unwrap();
    for usage in [WRITE, EdgeUse::Read] {
        assert_eq!(
            restart.charge(&p, usage, 1).await,
            Err(Error::RateLimited(until))
        );
    }
}
