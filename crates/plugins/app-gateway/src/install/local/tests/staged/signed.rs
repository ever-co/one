//! Start with signed bytes, derive the private route and run the real
//! release workflow. The target fixture starts an isolated socket service
//! instead of pulling an image or starting a container on the host.

use super::{
    AppRef, AppRoute, AppUpstream, Arc, EXAMPLE, GatewayWish, Installer, Mutex, OneError, Path,
    PgPool, ProbeCall, ProbeHub, ProbeMethod, Published, UnixListener, json, mpsc, promoted,
    staged_server, still_private, unpublished,
};
use ever_one_app_gateway_api::{AppProbes, GatewayApps};
use ever_one_app_release::private::{
    Approval, Authority, Destination, Target, digest,
    testing::{container, document},
};
use ever_one_deploy_api::workload_target::{
    Subject, TargetError, TargetHealth, TargetKind, TargetRow,
};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::task::JoinHandle;

const CHECK: &str = "/health.json";

struct Lease {
    approved: String,
    valid: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Authority for Lease {
    async fn check(&self, proposal: &Approval) -> Result<(), OneError> {
        if self.valid.load(Ordering::SeqCst) && self.approved == proposal.hash() {
            Ok(())
        } else {
            Err(OneError::forbidden("placement lease unavailable"))
        }
    }
}

type Service = (mpsc::Receiver<bool>, JoinHandle<()>);

struct SocketTarget {
    version: String,
    socket: Mutex<Option<UnixListener>>,
    service: Arc<Mutex<Option<Service>>>,
    lease: Arc<AtomicBool>,
    interrupt: AtomicBool,
}

fn failed() -> TargetError {
    TargetError::Invalid("private fixture check failed".into())
}

#[async_trait::async_trait]
impl Target for SocketTarget {
    fn upstream(&self) -> AppUpstream {
        AppUpstream::Port(8080)
    }

    fn fingerprint(&self) -> String {
        digest(&json!([self.version, EXAMPLE, CHECK, self.upstream()]))
    }

    async fn stage(&self) -> Result<(), TargetError> {
        let socket = self.socket.lock().unwrap().take().ok_or_else(failed)?;
        let service = staged_server(socket, None);
        *self.service.lock().unwrap() = Some(service);
        Ok(())
    }

    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        probes: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        if route.host != EXAMPLE
            || route.upstream != self.upstream()
            || route.check_paths != [CHECK]
            || request.is_some()
        {
            return Err(failed());
        }
        ever_one_app_release::private::ObservedTarget::verify(self, route, probes).await?;
        // Lose authority only after both checks passed. The release guard,
        // not this target, must prevent any policy from being published.
        if self.interrupt.swap(false, Ordering::SeqCst) {
            self.lease.store(false, Ordering::SeqCst);
        }
        publishers
            .get()
            .map_err(|_| failed())?
            .publish(route, request)
            .await
            .map_err(|_| failed())
    }
}

#[async_trait::async_trait]
impl ever_one_app_release::private::ObservedTarget for SocketTarget {
    async fn uploaded(&self) -> Result<bool, TargetError> {
        Ok(self.socket.lock().unwrap().is_none())
    }
    async fn verify(&self, route: &AppRoute, probes: &AppProbes) -> Result<(), TargetError> {
        let provider = probes.get().map_err(|_| failed())?;
        for signed_in in [true, false] {
            let call = ProbeCall {
                app: route.app.clone(),
                version: self.version.clone(),
                path: CHECK.into(),
                method: ProbeMethod::Get,
                signed_in,
            };
            let result = provider.call(&call).await.map_err(|_| failed())?;
            if signed_in {
                if result.status != 200
                    || result.body_sha256
                        != ever_one_crypto::sigv4::sha256_hex(b"private check passed")
                {
                    return Err(failed());
                }
            } else if !matches!(result.status, 401 | 403) {
                return Err(failed());
            }
        }
        Ok(())
    }
}

async fn committed(pool: &PgPool, wish: &GatewayWish, route: &AppRoute) {
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM p_app_gateway.apps
          WHERE gateway_id=$1 AND app_id=$2 AND environment=$3 AND host=$4
            AND resource_id=$5 AND route=$6 AND access=$7 AND rights=$8
            AND check_paths=$9 AND proposed IS NULL AND closed_at IS NULL)",
    )
    .bind(&wish.gateway)
    .bind(&route.app.app)
    .bind(&route.app.environment)
    .bind(&route.host)
    .bind(&route.resource)
    .bind(json!(route.upstream))
    .bind(json!(route.access))
    .bind(json!(route.rights))
    .bind(json!(route.check_paths))
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(active, "expected the signed release's active route");
}

pub(in super::super) async fn signed_container(
    pool: &PgPool,
    installer: &Installer,
    hub: &ProbeHub,
    wish: &GatewayWish,
    upstream: UnixListener,
    entry: &Path,
    recovery: bool,
) {
    let signed = container(&document(8080, CHECK)).unwrap();
    let mut node = TargetRow::new(&wish.target, TargetKind::Node, "test");
    node.workspace = Some(wish.workspace);
    node.health = TargetHealth::Healthy;
    let subject = Subject::new(
        wish.workspace,
        ever_one_core::ProjectId::new().to_string(),
        "env_notes",
        "res_notes",
    );
    let app = AppRef {
        workspace: wish.workspace,
        app: "app_notes".into(),
        environment: "production".into(),
    };
    let program = ever_one_programs::ProgramId::new();
    let candidate = signed
        .private_container(Destination {
            wish,
            target: &node,
            subject: &subject,
            app: &app,
            name: "notes",
            host: EXAMPLE,
            program: program.as_str(),
        })
        .unwrap();
    let service = Arc::new(Mutex::new(None));
    let valid = Arc::new(AtomicBool::new(true));
    let target = SocketTarget {
        version: candidate.version().into(),
        socket: Mutex::new(Some(upstream)),
        service: service.clone(),
        lease: valid.clone(),
        interrupt: AtomicBool::new(!recovery),
    };
    let deployment = candidate.bind(target).unwrap();
    let proposal = deployment.proposal();
    assert_eq!(proposal.route.access.roles, ["editor"]);
    assert_eq!(proposal.envelope, signed.envelope_digest());
    assert_eq!(proposal.package, signed.details().digest);
    assert_eq!(proposal.publisher, signed.publisher_digest());
    assert_eq!(proposal.route.app, app);
    let route = proposal.route.clone();
    let lease = Arc::new(Lease {
        approved: proposal.hash(),
        valid: valid.clone(),
    });
    let publisher = crate::apps::Publisher::new(
        pool.clone(),
        installer.backends.clone(),
        Arc::default(),
        None,
    )
    .with_probes(hub.clone());
    let publishers = GatewayApps::new();
    publishers.install(Arc::new(publisher)).unwrap();

    let pending = deployment.review(lease, &publishers).await.unwrap();
    assert!(pending.question().is_none());
    assert_eq!(pending.confirmed().await.unwrap(), None);
    unpublished(pool, wish).await;
    valid.store(false, Ordering::SeqCst);
    assert!(pending.stage().await.is_err());
    assert!(pending.confirmed().await.is_err());
    assert!(service.lock().unwrap().is_none());

    valid.store(true, Ordering::SeqCst);
    if recovery {
        use ever_one_app_release::{
            private::testing::Journal,
            stages::{Advance, Continue, Stage, StageError},
        };
        let journal = Journal::default();
        let advance = || pending.advance(&signed, "rel_notes", "dpl_notes", &journal);
        assert!(matches!(
            advance().await,
            Advance::Applied(Stage::Uploaded, _)
        ));
        let (mut rx, app) = service.lock().unwrap().take().unwrap();
        still_private(entry, &mut rx).await;
        unpublished(pool, wish).await;
        let result = advance().await;
        assert!(
            matches!(
                result,
                Advance::Stopped(
                    Stage::Live,
                    StageError {
                        go_on: Continue::Retry,
                        ..
                    }
                ) | Advance::Live(_)
            ),
            "{result:?}"
        );
        let version: i64 = sqlx::query_scalar(
            "SELECT version FROM p_app_gateway.publications WHERE gateway_id=$1",
        )
        .bind(&wish.gateway)
        .fetch_one(pool)
        .await
        .unwrap();
        let version = u64::try_from(version).unwrap();
        promoted(pool, wish, version).await;
        assert_eq!(pending.confirmed().await.unwrap(), Some(version));
        // Drain the two signed observations (verification and switch)
        // before asking the two-slot fixture to receive another request.
        assert_eq!(rx.try_recv(), Ok(true));
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(rx.try_recv().is_err());
        let live = advance().await;
        assert!(matches!(live, Advance::Live(_)), "{live:?}");
        assert_eq!(pending.confirmed().await.unwrap(), Some(version));
        // A fresh signed request when recovering. Anonymous calls never
        // reach this socket.
        assert_eq!(rx.try_recv(), Ok(true));
        committed(pool, wish, &route).await;
        still_private(entry, &mut rx).await;
        app.abort();
        return;
    }
    let staged = pending.stage().await.unwrap();
    let (mut rx, app) = service.lock().unwrap().take().unwrap();
    still_private(entry, &mut rx).await;
    unpublished(pool, wish).await;
    assert!(staged.promote().await.is_err());
    assert!(!valid.load(Ordering::SeqCst));
    assert_eq!(rx.try_recv(), Ok(true));
    unpublished(pool, wish).await;
    still_private(entry, &mut rx).await;

    // Restoring the lease requires a fresh pair of signed checks.
    valid.store(true, Ordering::SeqCst);
    let Published::Accepted { version } = staged.promote().await.unwrap() else {
        panic!("private release not accepted");
    };
    assert_eq!(rx.try_recv(), Ok(true));
    promoted(pool, wish, version).await;
    assert_eq!(pending.confirmed().await.unwrap(), Some(version));
    assert_eq!(pending.confirmed().await.unwrap(), Some(version));
    valid.store(false, Ordering::SeqCst);
    assert!(pending.confirmed().await.is_err());
    valid.store(true, Ordering::SeqCst);
    committed(pool, wish, &route).await;
    still_private(entry, &mut rx).await;
    app.abort();
}
