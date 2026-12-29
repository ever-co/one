//! Installer → publisher review → signed probe → promotion. No test creates
//! an app row, writes a policy, or hands an order directly to the gateway.
//! The additional-rights scenario supplies its own approvals service.
//! The signed container scenario supplies its own target and lease.
use ever_one_app_gateway_api::{
    Access, AppPublisher, AppRef, AppRoute, AppSignIn, AppUpstream, DefaultAccess, GatewayWish,
    ProbeCall, ProbeMethod, Published, apps::ReleaseReview,
};
use ever_one_app_gateway_link::probe::ProbeHub;
use ever_one_approvals_api::{ApprovalRecords, Approvals, Consumption, Question, Ticket};
use ever_one_core::OneError;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

use super::{Duration, EXAMPLE, Installer, Path, UnixListener, request, sleep, timeout};

mod signed;
pub(super) use signed::signed_container;

#[derive(Default)]
struct Decision {
    asked: Option<(Ticket, String)>,
    approved: bool,
    spent: bool,
    revoke_in_flight: bool,
}

impl Decision {
    fn allows(&self, ticket: &Ticket, question: &Question) -> Result<bool, OneError> {
        Ok(self.approved
            && !self.spent
            && self.asked.as_ref() == Some(&(ticket.clone(), question.bound_to.clone()))
            && ticket.payload_hash == question.hash()?)
    }
}

#[derive(Default)]
struct Inbox(Mutex<Decision>);

#[async_trait::async_trait]
impl Approvals for Inbox {
    async fn open(&self, question: &Question) -> Result<Ticket, OneError> {
        assert_eq!(question.kind, "app.rights");
        assert_eq!(question.payload["app"], "app_notes");
        let ticket = Ticket {
            id: "apr_fixture".into(),
            version: 1,
            payload_hash: question.hash()?,
        };
        let mut state = self.0.lock().unwrap();
        assert!(state.asked.is_none());
        state.asked = Some((ticket.clone(), question.bound_to.clone()));
        Ok(ticket)
    }
    async fn approved(&self, ticket: &Ticket, question: &Question) -> Result<bool, OneError> {
        self.0.lock().unwrap().allows(ticket, question)
    }
    async fn claim(&self, ticket: &Ticket, question: &Question) -> Result<Consumption, OneError> {
        let mut state = self.0.lock().unwrap();
        if !state.allows(ticket, question)? {
            return Ok(Consumption::Denied);
        }
        state.spent = true;
        Ok(Consumption::Granted)
    }
    async fn ask(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: &Question,
    ) -> Result<Ticket, OneError> {
        panic!("no cross-plugin transaction")
    }
    async fn revise(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: &Ticket,
        _: &Question,
    ) -> Result<Ticket, OneError> {
        panic!("no edits to signed release")
    }
    async fn consume(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: &Ticket,
        _: &Question,
    ) -> Result<Consumption, OneError> {
        panic!("no cross-plugin transaction")
    }
}

fn staged_route(wish: &GatewayWish, wider: bool) -> AppRoute {
    let mut route = AppRoute {
        app: AppRef {
            workspace: wish.workspace,
            app: "app_notes".into(),
            environment: "production".into(),
        },
        target: wish.target.clone(),
        resource: Some("res_notes".into()),
        host: EXAMPLE.into(),
        upstream: AppUpstream::Port(8080),
        access: Access::default(),
        rights: vec![],
        sign_in: AppSignIn::default(),
        closed_paths: vec!["/internal".into()],
        check_paths: vec!["/health.json".into()],
    };

    if wider {
        route.access.default = DefaultAccess::SignedIn;
        route.rights =
            vec![serde_json::from_value(json!({"kind":"access","name":"signed-in"})).unwrap()];
    }
    route
}

async fn still_private(entry: &Path, rx: &mut mpsc::Receiver<bool>) {
    let ordinary = request(entry, EXAMPLE, "/health.json", "", "").await;
    assert!(!(200..300).contains(&ordinary.status));
    assert!(!ordinary.body.contains("private check passed"));
    assert!(rx.try_recv().is_err());
}

async fn unpublished(pool: &PgPool, wish: &GatewayWish) {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM p_app_gateway.apps WHERE gateway_id=$1)")
            .bind(&wish.gateway)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!exists);
}

async fn promoted(pool: &PgPool, wish: &GatewayWish, version: u64) {
    timeout(Duration::from_secs(12), async {
        loop {
            let state: (i64, Value) = sqlx::query_as(
                "SELECT confirmed_version, report FROM p_app_gateway.gateways WHERE id=$1",
            )
            .bind(&wish.gateway)
            .fetch_one(pool)
            .await
            .unwrap();
            if state.0 == i64::try_from(version).unwrap() {
                assert!(state.1.get("probe").is_none());
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the gateway accepted the promoted policy");
}

fn staged_server(
    upstream: UnixListener,
    active: Option<Arc<Inbox>>,
) -> (mpsc::Receiver<bool>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let router = axum::Router::new().route(
        "/health.json",
        axum::routing::get(move |headers: axum::http::HeaderMap| async move {
            if let Some(active) = active {
                let mut decision = active.0.lock().unwrap();
                if decision.revoke_in_flight {
                    decision.revoke_in_flight = false;
                    decision.approved = false;
                }
            }
            let valid = headers.contains_key("x-ever-identity")
                && !headers.contains_key("x-ever-route")
                && !headers.contains_key("authorization")
                && !headers.contains_key("cookie");
            tx.send(valid).await.unwrap();
            "private check passed"
        }),
    );
    let app = tokio::spawn(async move { axum::serve(upstream, router).await.unwrap() });
    (rx, app)
}

pub(super) async fn private_probe(
    pool: &PgPool,
    installer: &Installer,
    hub: &ProbeHub,
    wish: &GatewayWish,
    upstream: UnixListener,
    entry: &Path,
    wider: bool,
) {
    let inbox = Arc::new(Inbox::default());
    let records = ApprovalRecords::default();
    records.install(inbox.clone()).unwrap();
    let publisher = crate::apps::Publisher::new(
        pool.clone(),
        installer.backends.clone(),
        Arc::default(),
        None,
    )
    .with_records(records)
    .with_probes(hub.clone());
    let route = staged_route(wish, wider);
    let release = ReleaseReview {
        environment_id: "env_fixture".into(),
        program: ever_one_programs::ProgramId::new().as_str().into(),
        package: format!("sha256:{}", "a".repeat(64)),
        envelope: format!("sha256:{}", "c".repeat(64)),
    };
    let reviewed = publisher.review(&route, release.clone()).await.unwrap();
    assert_eq!(reviewed.request.is_some(), wider);
    let scoped = reviewed.publishers.get().unwrap();
    assert!(publisher.private_probes(wish).await.is_err());
    unpublished(pool, wish).await;
    if wider {
        assert!(scoped.private_probes(wish).await.is_err());
        assert!(!inbox.0.lock().unwrap().spent);
        inbox.0.lock().unwrap().approved = true;
    }
    let probe = scoped.private_probes(wish).await.unwrap().get().unwrap();
    let mut call = ProbeCall {
        app: route.app.clone(),
        version: release.package,
        method: ProbeMethod::Get,
        signed_in: false,
        path: "/health.json".into(),
    };
    assert!(probe.call(&call).await.is_err());
    call.version = release.envelope;
    let (mut rx, app) = staged_server(upstream, Some(inbox.clone()));

    still_private(entry, &mut rx).await;
    assert!(matches!(probe.call(&call).await.unwrap().status, 401 | 403));
    assert!(rx.try_recv().is_err());
    call.signed_in = true;
    if wider {
        inbox.0.lock().unwrap().approved = false;
        assert!(probe.call(&call).await.is_err());
        assert!(rx.try_recv().is_err());
        {
            let mut decision = inbox.0.lock().unwrap();
            decision.approved = true;
            decision.revoke_in_flight = true;
        }
        assert!(probe.call(&call).await.is_err());
        // The handler records the request before returning its response.
        // An unrelated refusal must fail here without waiting for a send.
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(!inbox.0.lock().unwrap().approved);
        inbox.0.lock().unwrap().approved = true;
    }
    let answer = probe.call(&call).await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(
        answer.body_sha256,
        ever_one_crypto::sigv4::sha256_hex(b"private check passed")
    );
    assert_eq!(rx.try_recv(), Ok(true));
    still_private(entry, &mut rx).await;
    unpublished(pool, wish).await;
    assert!(!inbox.0.lock().unwrap().spent);
    let change = scoped
        .publish(&route, reviewed.request.as_deref())
        .await
        .unwrap();
    let Published::Accepted { version } = change else {
        panic!("release not promoted")
    };
    assert_eq!(inbox.0.lock().unwrap().spent, wider);
    promoted(pool, wish, version).await;
    assert!(
        timeout(Duration::from_secs(3), probe.call(&call))
            .await
            .expect("stale handle must be refused without dispatch")
            .is_err()
    );
    still_private(entry, &mut rx).await;
    app.abort();
}
