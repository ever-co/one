//! Crash/restart coverage for node registration.

use async_trait::async_trait;
use ever_one_app_gateway_api::{
    Form, GatewayHost, GatewayHosts, GatewayWish, HostState, HostStep, PlanLine,
};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
use ever_one_programs::{Point, ProgramId, Starter, Status as RunStatus, harness::ProgramHarness};
use ever_one_secrets_api::SecretsBackends;
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{
    ClaimState, Install, InstallAccess, Installer, NodeProofs, NodeReceipt, Request, Status,
};
use crate::testing::Memory;

fn key() -> Es256PublicKey {
    *Es256Signer::generate().unwrap().1.public()
}

struct Node {
    control: Es256PublicKey,
    state: Mutex<Observed>,
    authorized: AtomicBool,
}

struct Observed {
    resources: u8,
    starts: u8,
    wish: Option<GatewayWish>,
    claim: ClaimState,
    missing: bool,
    wrong_key: bool,
    private: bool,
}

impl Observed {
    fn host(&self) -> HostState {
        HostState {
            serving: self.wish.as_ref().map(|w| w.digest.clone()),
            healthy: self.wish.is_some(),
            private_network: self.private,
            ..HostState::default()
        }
    }
}

#[async_trait]
impl InstallAccess for Node {
    async fn authorize(&self, request: &Request) -> Result<(), OneError> {
        if self.authorized.load(Ordering::SeqCst) && request.actor == "act_admin" {
            Ok(())
        } else {
            Err(OneError::forbidden("private denial detail"))
        }
    }
}

#[async_trait]
impl GatewayHost for Node {
    fn kind(&self) -> &'static str {
        "node"
    }
    fn forms(&self) -> &'static [Form] {
        &[Form::Server]
    }
    async fn plan(&self, _: &GatewayWish) -> Result<Vec<PlanLine>, OneError> {
        Ok(vec![])
    }
    async fn apply(&self, wish: &GatewayWish, step: HostStep) -> Result<HostState, OneError> {
        let mut observed = self.state.lock().unwrap();
        match step {
            HostStep::Resources => {
                if observed.resources == 0 {
                    observed.resources += 1;
                }
            }
            HostStep::Start => {
                assert_eq!(observed.resources, 1);
                observed.starts += 1;
                observed.wish = Some(wish.clone());
            }
            _ => panic!("installer requested a destructive action"),
        }
        Ok(observed.host())
    }
    async fn look(&self, _: WorkspaceId, _: &str) -> Result<HostState, OneError> {
        Ok(self.state.lock().unwrap().host())
    }
    async fn reset_first_admin(
        &self,
        _: WorkspaceId,
        _: &str,
        _: [u8; 32],
    ) -> Result<(), OneError> {
        panic!("initial installation must never reset an administrator")
    }
}

#[async_trait]
impl NodeProofs for Node {
    async fn observe(&self, _: &GatewayWish, owner: &str) -> Result<Option<NodeReceipt>, OneError> {
        let state = self.state.lock().unwrap();
        if state.missing {
            return Ok(None);
        }
        Ok(Some(NodeReceipt {
            wish: state.wish.clone().unwrap(),
            generation: 1,
            owner: owner.into(),
            control: if state.wrong_key { key() } else { self.control },
            claim: state.claim,
        }))
    }
    async fn arm_first(
        &self,
        _: &GatewayWish,
        _: &str,
        hash: [u8; 32],
        expires_at: i64,
    ) -> Result<(), OneError> {
        let mut state = self.state.lock().unwrap();
        if state.claim != ClaimState::Unclaimed {
            return Err(OneError::conflict("already armed"));
        }
        state.claim = ClaimState::Offered { hash, expires_at };
        Ok(())
    }
}

struct Fixture {
    harness: ProgramHarness,
    installer: Installer,
    request: Request,
    node: Arc<Node>,
    backend: Arc<Memory>,
}

impl Fixture {
    async fn new() -> Option<Self> {
        Self::with_host(true).await
    }

    async fn with_host(configured: bool) -> Option<Self> {
        let harness = ProgramHarness::new().await.unwrap()?;
        crate::testing::tables(&mut harness.pool().acquire().await.unwrap()).await;
        let backend = Arc::new(Memory::default());
        let backends = SecretsBackends::new();
        backends.register(backend.clone()).unwrap();
        let hosts = GatewayHosts::new();
        let node = Arc::new(Node {
            control: key(),
            authorized: AtomicBool::new(true),
            state: Mutex::new(Observed {
                resources: 0,
                starts: 0,
                wish: None,
                claim: ClaimState::Unclaimed,
                missing: false,
                wrong_key: false,
                private: true,
            }),
        });
        if configured {
            hosts.register(node.clone()).unwrap();
        }
        let installer = Installer::new(hosts, node.clone(), node.clone(), backends);
        harness
            .register(Install::new(Some(installer.clone())))
            .unwrap();
        let request = Request {
            actor: "act_admin".into(),
            workspace: WorkspaceId::new(),
            gateway: "gtw_setup".into(),
            target: "tgt_node".into(),
            home_host: "apps.example.org".into(),
            digest: format!("sha256:{}", "3".repeat(64)),
        };
        Some(Self {
            harness,
            installer,
            request,
            node,
            backend,
        })
    }
    fn starter(&self) -> Starter {
        Starter::new(self.harness.engine())
    }
    async fn start(&self) -> ProgramId {
        self.installer
            .start(self.harness.pool(), &self.starter(), self.request.clone())
            .await
            .unwrap()
            .id
    }
    async fn status(&self) -> Status {
        self.installer
            .status(self.harness.pool(), &self.request)
            .await
            .unwrap()
    }
    async fn waiting(&self, cause: &str) {
        let status = self.status().await;
        let Status::Waiting(why) = status else {
            panic!("expected {cause}, got {status:?}");
        };
        assert_eq!(why.cause, cause);
        assert!(!why.remedy.is_empty());
    }
    async fn drive(&self) {
        self.harness.advance(Duration::from_secs(31));
        self.harness.run_until_idle().await.unwrap();
    }
    async fn confirm(&self) {
        // The link handler calls this only after verifying the gateway's proof.
        let mut tx = self.harness.pool().begin().await.unwrap();
        crate::control::report_in(
            &mut tx,
            &self.request.gateway,
            1,
            &json!({
                "number":1,"gateway":self.request.gateway,
                "program":{"digest":self.request.digest},"policy":{"stored":1}
            }),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    async fn app(&self) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO p_app_gateway.apps
            (gateway_id,app_id,environment,host,route,access,sign_in,rights)
            VALUES ($1,'app_demo','production','demo.example.org','{\"port\":8080}','{}','{}','[]')")
        .bind(&self.request.gateway).execute(self.harness.pool()).await.map(|_|())
    }

    async fn claim(&self) -> Result<super::ClaimLink, OneError> {
        self.installer
            .issue_claim(self.harness.pool(), &self.starter(), &self.request)
            .await
    }
    fn consume(&self, fragment: &str, now: i64) -> bool {
        use std::fmt::Write as _;
        let mut state = self.node.state.lock().unwrap();
        let ClaimState::Offered { hash, expires_at } = state.claim else {
            return false;
        };
        let mut expected = String::new();
        for byte in hash {
            write!(expected, "{byte:02x}").unwrap();
        }
        if now >= expires_at || expected != ever_one_crypto::sigv4::sha256_hex(fragment.as_bytes())
        {
            return false;
        }
        state.claim = ClaimState::Claimed;
        true
    }
}

#[tokio::test]
async fn each_install_step_recovers_from_a_worker_crash() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    let id = f.start().await;
    for label in [
        "plan",
        "resources",
        "start",
        "pin",
        "policy",
        "claim",
        "check",
    ] {
        for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
            f.harness.crash_at(label, point);
        }
    }
    for _ in 0..18 {
        f.drive().await;
        f.harness = f.harness.restart();
    }
    f.drive().await;
    f.waiting("policy_not_confirmed").await;
    assert!(f.claim().await.is_err());
    let refused = f.app().await.unwrap_err();
    assert!(refused.to_string().contains("gateway_not_ready"));
    f.confirm().await;
    f.drive().await;
    f.waiting("administrator_claim_required").await;
    let now = f.starter().now().unix_timestamp();
    let link = f.claim().await.unwrap();
    let fragment = link
        .expose()
        .strip_prefix("https://apps.example.org/.ever/claim#")
        .unwrap();
    assert!(fragment.len() >= 40);
    assert!(!format!("{link:?}").contains(fragment));
    let rows: String = sqlx::query_scalar(
        "SELECT row_to_json(i)::text || row_to_json(g)::text
         FROM p_app_gateway.node_installations i JOIN p_app_gateway.gateways g ON g.id=i.gateway_id
         WHERE i.gateway_id=$1",
    )
    .bind(&f.request.gateway)
    .fetch_one(f.harness.pool())
    .await
    .unwrap();
    assert!(!rows.contains(fragment));
    assert!(f.claim().await.is_err());
    assert!(!f.consume(fragment, now + 3600));
    assert!(f.consume(fragment, now + 3599));
    assert!(!f.consume(fragment, now + 3599));
    for _ in 0..4 {
        f.drive().await;
        f.harness = f.harness.restart();
    }
    assert_eq!(f.harness.crashes().hits().len(), 21);
    let view = f.harness.get(&id).await.unwrap();
    assert_eq!(view.status, RunStatus::Succeeded);
    assert!(!serde_json::to_string(&view).unwrap().contains(fragment));
    assert_eq!(f.status().await, Status::Ready);
    assert!(f.claim().await.is_err());
    let repair = f.start().await;
    f.drive().await;
    assert_eq!(
        f.harness.status(&repair).await.unwrap(),
        RunStatus::Succeeded
    );
    assert_eq!(f.status().await, Status::Ready);
    assert_eq!(f.backend.names().len(), 1);
    let policies: i64 = sqlx::query_scalar("SELECT count(*) FROM p_app_gateway.policies")
        .fetch_one(f.harness.pool())
        .await
        .unwrap();
    assert_eq!(policies, 1);
    f.app().await.unwrap();
    let node = f.node.state.lock().unwrap();
    assert_eq!((node.resources, node.starts), (1, 1));
}

#[tokio::test]
async fn authorization_scope_receipts_and_health_are_independent_gates() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let mut request = f.request.clone();
    request.actor = "act_member".into();
    assert!(
        f.installer
            .start(f.harness.pool(), &f.starter(), request)
            .await
            .is_err()
    );
    assert_eq!(f.backend.names().len(), 0);
    f.node.state.lock().unwrap().missing = true;
    let id = f.start().await;
    assert!(
        f.installer
            .start(f.harness.pool(), &f.starter(), f.request.clone())
            .await
            .is_err()
    );
    let mut other = f.request.clone();
    other.gateway = "gtw_other".into();
    assert!(
        f.installer
            .start(f.harness.pool(), &f.starter(), other)
            .await
            .is_err()
    );
    f.drive().await;
    f.waiting("node_receipt_missing").await;
    assert_eq!(f.harness.status(&id).await.unwrap(), RunStatus::Waiting);
    f.node.state.lock().unwrap().missing = false;
    f.node.state.lock().unwrap().private = false;
    f.drive().await;
    f.waiting("node_not_private").await;
    f.node.state.lock().unwrap().private = true;
    f.node.state.lock().unwrap().claim = ClaimState::Unavailable;
    f.drive().await;
    f.waiting("claim_receipt_missing").await;
    f.node.state.lock().unwrap().claim = ClaimState::Unclaimed;
    f.drive().await;
    f.waiting("policy_not_confirmed").await;
    f.confirm().await;
    f.node.state.lock().unwrap().wrong_key = true;
    f.drive().await;
    f.waiting("node_pin_changed").await;
    assert!(f.claim().await.is_err());
    f.node.state.lock().unwrap().wrong_key = false;
    f.node.authorized.store(false, Ordering::SeqCst);
    f.drive().await;
    assert!(f.claim().await.is_err());
    f.node.authorized.store(true, Ordering::SeqCst);
    f.waiting("install_access_required").await;
    assert_eq!(f.harness.status(&id).await.unwrap(), RunStatus::Waiting);
}

#[tokio::test]
async fn no_host_never_means_a_successful_empty_installation() {
    let Some(f) = Fixture::with_host(false).await else {
        return;
    };
    let id = f.start().await;
    f.drive().await;
    assert_eq!(f.harness.status(&id).await.unwrap(), RunStatus::Waiting);
    f.waiting("node_host_missing").await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM p_app_gateway.gateways")
        .fetch_one(f.harness.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn a_wrong_or_stale_report_and_a_local_reset_cannot_enroll_a_new_administrator() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    f.start().await;
    f.drive().await;
    let mut conn = f.harness.pool().acquire().await.unwrap();
    crate::control::report_in(
        &mut conn,
        &f.request.gateway,
        1,
        &json!({
            "number":1,"gateway":f.request.gateway,
            "program":{"digest":format!("sha256:{}","4".repeat(64))},"policy":{"stored":1}
        }),
    )
    .await
    .unwrap();
    assert!(f.claim().await.is_err());
    crate::control::report_in(
        &mut conn,
        &f.request.gateway,
        2,
        &json!({
            "number":2,"gateway":f.request.gateway,
            "program":{"digest":f.request.digest},"policy":{"stored":1}
        }),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE p_app_gateway.gateways SET last_seen_at=now()-interval '10 minutes'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(f.claim().await.is_err());
    crate::control::report_in(
        &mut conn,
        &f.request.gateway,
        3,
        &json!({
            "number":3,"gateway":f.request.gateway,
            "program":{"digest":f.request.digest},"policy":{"stored":1}
        }),
    )
    .await
    .unwrap();
    let link = f.claim().await.unwrap();
    let (_, fragment) = link.expose().split_once('#').unwrap();
    assert!(f.consume(fragment, f.starter().now().unix_timestamp()));
    f.drive().await;
    assert_eq!(f.status().await, Status::Ready);
    f.node.state.lock().unwrap().claim = ClaimState::Unclaimed;
    f.start().await;
    f.drive().await;
    f.waiting("local_recovery_required").await;
    assert!(f.claim().await.is_err());
}
