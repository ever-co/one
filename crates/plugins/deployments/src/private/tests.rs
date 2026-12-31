//! Real deployment records, sessions, parent and child leases. The directory
//! and the target are isolated test providers.

use super::*;
use ever_one_app_gateway_api::{
    AppProbes, AppRef, AppRoute, AppUpstream, Form, GatewayMode, GatewayWish, Place, Published,
};
use ever_one_app_release::private::{
    Destination,
    testing::{Permit, document, signed_container},
};
use ever_one_core::{AccountId, ProjectId, SessionId, WorkspaceId};
use ever_one_deploy_api::{
    workload::sha256,
    workload_target::{Subject, TargetError, TargetHealth, TargetKind, TargetRow},
};
use ever_one_plugin_api::Plugin;
use ever_one_programs::{
    ChildOptions, Flow, Program, Spec, StartOptions, Status, StepResult, harness::ProgramHarness,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct Directory {
    denied: AtomicBool,
    trust_paused: AtomicBool,
}

#[async_trait]
impl Current for Directory {
    async fn check(&self, _: &Principal, row: &Reservation, _: &Approval) -> Result<(), OneError> {
        if row.generation != 3 || self.denied.load(Ordering::SeqCst) {
            return Err(denied());
        }
        Ok(())
    }
}

struct Issuer {
    directory: Arc<Directory>,
    key: String,
    workspace: WorkspaceId,
}

#[async_trait]
impl ever_one_deploy_api::pipeline::AppSigner for Issuer {
    async fn approved(
        &self,
        workspace: WorkspaceId,
        fingerprint: &str,
    ) -> Result<String, OneError> {
        if self.workspace != workspace
            || self.directory.trust_paused.load(Ordering::SeqCst)
            || ever_one_app_release::publisher_digest(&self.key).unwrap() != fingerprint
        {
            return Err(denied());
        }
        Ok(self.key.clone())
    }
}

struct Candidate {
    calls: Arc<AtomicUsize>,
    controller: PrivateApps,
    operator: Principal,
}

#[async_trait]
impl Target for Candidate {
    fn upstream(&self) -> AppUpstream {
        AppUpstream::Port(8080)
    }
    fn fingerprint(&self) -> String {
        sha256("plan")
    }
    async fn stage(&self) -> Result<(), TargetError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        _: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        // A person withdrew the decision while the target was awaiting a probe.
        self.controller
            .revoke(&self.operator, route.app.workspace, "dpl_test")
            .await
            .unwrap();
        publishers
            .get()
            .unwrap()
            .publish(route, request)
            .await
            .map_err(|_| TargetError::Invalid("confirmation withdrawn".into()))
    }
}

#[async_trait]
impl ever_one_app_release::private::ObservedTarget for Candidate {
    async fn uploaded(&self) -> Result<bool, TargetError> {
        Ok(self.calls.load(Ordering::SeqCst) > 0)
    }
    async fn verify(&self, _: &AppRoute, _: &AppProbes) -> Result<(), TargetError> {
        Ok(())
    }
}

struct Pipeline;

#[async_trait]
impl Program for Pipeline {
    const KIND: &'static str = "deployments.pipeline";
    type State = bool;

    fn spec(&self) -> Spec {
        Spec {
            start: "rollout",
            group: Some("resource-deploy"),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, started: &mut bool) -> StepResult {
        if *started {
            return Flow::done(&());
        }
        let parent = cx.id().to_string();
        cx.start_child::<Rollout>(Some("res_main"), &parent, ChildOptions::default())
            .await?;
        *started = true;
        Ok(Flow::WaitChildren)
    }
}

struct Rollout {
    controller: PrivateApps,
    operator: Principal,
    project: String,
    directory: Arc<Directory>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Program for Rollout {
    const KIND: &'static str = "deployments.rollout";
    type State = String;

    fn spec(&self) -> Spec {
        Spec {
            start: "apply",
            group: Some("resource-lifecycle"),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, parent: &mut String) -> StepResult {
        let workspace = cx.workspace().unwrap();
        let program = cx.id().to_string();
        let mut target = TargetRow::new("tgt_host", TargetKind::Node, "test");
        target.workspace = Some(workspace);
        target.health = TargetHealth::Healthy;
        let wish = GatewayWish {
            workspace,
            gateway: "gtw_test".into(),
            target: target.id.clone(),
            home_host: "apps.example.org".into(),
            form: Form::Server,
            place: Place::Yours,
            mode: GatewayMode::On,
            digest: sha256("gateway"),
            policy_key: json!({"kty":"EC"}),
        };
        let app = AppRef {
            workspace,
            app: "app_notes".into(),
            environment: "development".into(),
        };
        let subject = Subject::new(workspace, &self.project, "env_test", "res_main");
        let signed = self.release(workspace);
        let plan = |host: &str| {
            signed
                .private_container(Destination {
                    wish: &wish,
                    target: &target,
                    subject: &subject,
                    app: &app,
                    name: "notes",
                    host,
                    program: &program,
                })
                .unwrap()
                .bind(Candidate {
                    calls: self.calls.clone(),
                    controller: self.controller.clone(),
                    operator: self.operator.clone(),
                })
                .unwrap()
        };
        let row = Reservation {
            deployment: "dpl_test".into(),
            pipeline: parent.clone(),
            release: "rel_test".into(),
            generation: 3,
        };
        let original = plan("notes.example.org");
        let p = original.proposal();
        let body = signed
            .private_container(Destination {
                wish: &wish,
                target: &target,
                subject: &subject,
                app: &app,
                name: "notes",
                host: "notes.example.org",
                program: &program,
            })
            .unwrap();
        check_drift(&row, p, &target, body.workload());
        let wrong = plan("other.example.org");
        self.confirm(&row, &original, &wrong).await;
        // The real H02 parent and child are current. Gate the bundle on
        // a separate gateway decision even after operator confirmation.
        let permit = Permit::new(p, true);
        let gateways = permit.publishers().unwrap();
        let attempt = || {
            self.controller
                .advance(cx, &row, &signed, plan("notes.example.org"), &gateways)
        };
        assert!(attempt().await.is_err());
        self.controller
            .stages
            .install(Arc::new(
                ever_one_app_release::private::testing::Journal::default(),
            ))
            .unwrap();
        use ever_one_app_release::stages::{Advance, Stage};
        assert!(matches!(
            attempt().await.unwrap(),
            Advance::Stopped(Stage::Approved, _)
        ));
        permit.grant();
        self.directory.trust_paused.store(true, Ordering::SeqCst);
        assert!(attempt().await.is_err());
        self.directory.trust_paused.store(false, Ordering::SeqCst);
        assert_eq!(self.calls.load(Ordering::SeqCst), 0);
        self.stage(cx, &row, original, wrong, plan("notes.example.org"))
            .await;
        Flow::done(&())
    }
}

impl Rollout {
    fn release(&self, workspace: WorkspaceId) -> ever_one_app_release::Authenticated {
        let (key, pem) = ever_one_crypto::ecdsa::generate_p256().unwrap();
        let package = signed_container(&document(8080, "/ready"), &key).unwrap();
        let repo = ever_one_app_release::Source::parse("https://github.com/acme/notes").unwrap();
        let signed = ever_one_app_release::verify(&repo, None, &package, &pem).unwrap();
        self.controller
            .signers
            .install(Arc::new(Issuer {
                directory: self.directory.clone(),
                key: pem,
                workspace,
            }))
            .unwrap();
        signed
    }

    async fn stage(
        &self,
        cx: &StepCx<'_>,
        row: &Reservation,
        original: Deployment<Candidate>,
        wrong: Deployment<Candidate>,
        retry: Deployment<Candidate>,
    ) {
        let controller = &self.controller;
        let p = original.proposal();
        let permit = Permit::new(p, true);
        let gateways = permit.publishers().unwrap();
        assert!(
            controller
                .review(cx, row.clone(), wrong, &gateways)
                .await
                .is_err()
        );
        let pending = controller
            .review(cx, row.clone(), retry, &gateways)
            .await
            .unwrap();
        assert!(pending.stage().await.is_err());
        permit.grant();
        self.check_liveness(&pending, row).await;
        self.directory.denied.store(true, Ordering::SeqCst);
        assert!(pending.stage().await.is_err());
        self.directory.denied.store(false, Ordering::SeqCst);
        self.directory.trust_paused.store(true, Ordering::SeqCst);
        assert!(pending.stage().await.is_err());
        self.directory.trust_paused.store(false, Ordering::SeqCst);
        assert_eq!(self.calls.load(Ordering::SeqCst), 0);
        let staged = pending.stage().await.unwrap();
        assert!(staged.promote().await.is_err());
        assert!(pending.stage().await.is_err());
        assert!(
            controller
                .confirm(
                    row,
                    &original,
                    Decision {
                        operator: &self.operator,
                        publisher: &p.publisher,
                        hash: &row.hash(p)
                    }
                )
                .await
                .is_err()
        );
        assert_eq!(self.calls.load(Ordering::SeqCst), 1);
    }

    async fn check_liveness(&self, pending: &Pending<Candidate>, row: &Reservation) {
        let pool = &self.controller.pool;
        let session = self.operator.session().unwrap().to_string();
        sqlx::query("UPDATE one_sessions SET expires_at=now() WHERE id=$1")
            .bind(&session)
            .execute(pool)
            .await
            .unwrap();
        assert!(pending.stage().await.is_err());
        sqlx::query("UPDATE one_sessions SET expires_at=now()+interval '10 minutes' WHERE id=$1")
            .bind(&session)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE p_deployments.deployments SET release_id='rel_other' WHERE id=$1")
            .bind(&row.deployment)
            .execute(pool)
            .await
            .unwrap();
        assert!(pending.stage().await.is_err());
        sqlx::query("UPDATE p_deployments.deployments SET release_id=$2 WHERE id=$1")
            .bind(&row.deployment)
            .bind(&row.release)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn confirm(
        &self,
        row: &Reservation,
        original: &Deployment<Candidate>,
        wrong: &Deployment<Candidate>,
    ) {
        let controller = &self.controller;
        let p = original.proposal();
        let hash = row.hash(p);
        let decision = || Decision {
            operator: &self.operator,
            publisher: &p.publisher,
            hash: &hash,
        };
        self.directory.trust_paused.store(true, Ordering::SeqCst);
        assert!(controller.confirm(row, original, decision()).await.is_err());
        self.directory.trust_paused.store(false, Ordering::SeqCst);
        assert!(controller.confirm(row, wrong, decision()).await.is_err());
        assert!(
            controller
                .confirm(
                    row,
                    original,
                    Decision {
                        publisher: "wrong",
                        ..decision()
                    }
                )
                .await
                .is_err()
        );
        assert!(
            controller
                .confirm(
                    row,
                    original,
                    Decision {
                        operator: &Principal::Anonymous,
                        ..decision()
                    }
                )
                .await
                .is_err()
        );
        controller.confirm(row, original, decision()).await.unwrap();
        controller.confirm(row, original, decision()).await.unwrap();
        let other_hash = row.hash(wrong.proposal());
        assert!(
            controller
                .confirm(
                    row,
                    wrong,
                    Decision {
                        hash: &other_hash,
                        ..decision()
                    }
                )
                .await
                .is_err()
        );
    }
}

fn check_drift(
    row: &Reservation,
    app: &Approval,
    target: &TargetRow,
    workload: &ever_one_deploy_api::workload::Workload,
) {
    use ever_one_edge_api::HostOwner;
    use ever_one_resources_api::{
        model::PlacementSpec,
        slots::{ReleaseInfo, ResourceSnapshot},
    };

    let s = &app.subject;
    let host = HostOwner {
        workspace: s.workspace,
        environment: s.environment.clone(),
        resource: s.resource.clone(),
    };
    let generated = Some(app.route.host.as_str());
    let owners = std::slice::from_ref(&host);
    let release = ReleaseInfo {
        package: Some(format!("registry.test/owner/package@{}", app.package)),
        deployment_id: Some(row.deployment.clone()),
        private_app: Some(ever_one_resources_api::slots::PrivateAppBundle {
            signature: format!("registry.test/owner/package@{}", sha256("signature")),
            attachment: app.envelope.clone(),
            publisher: app.publisher.clone(),
            document: app.document.clone(),
        }),
        id: row.release.clone(),
        resource_id: s.resource.clone(),
        workload: workload.clone(),
        workload_hash: workload.hash(),
        config_hash: sha256("config"),
        commit: None,
    };
    let resource = ResourceSnapshot {
        workspace: s.workspace,
        environment: app.route.app.environment.clone(),
        environment_id: s.environment.clone(),
        id: s.resource.clone(),
        project_id: s.project.clone(),
        name: app.name.clone(),
        kind: "app".into(),
        placement: Some(PlacementSpec {
            target: target.id.clone(),
            pool: None,
            constraints: json!({}),
        }),
        current_release_id: None,
        ref_key: String::new(),
        untrusted: false,
        deleted: false,
        generation: row.generation,
        spec: json!({}),
    };
    let check = |r: &ResourceSnapshot, t: &TargetRow| {
        state::matches_live(row, app, r, &release, t, generated, owners)
    };
    assert!(check(&resource, target));
    for r in [
        ResourceSnapshot {
            untrusted: true,
            ..resource.clone()
        },
        ResourceSnapshot {
            generation: 4,
            ..resource.clone()
        },
        ResourceSnapshot {
            current_release_id: Some("rel_other".into()),
            ..resource.clone()
        },
        ResourceSnapshot {
            environment: "production".into(),
            ..resource.clone()
        },
        ResourceSnapshot {
            placement: None,
            ..resource.clone()
        },
    ] {
        assert!(!check(&r, target));
    }
    let mut moved = target.clone();
    moved.config = json!({"server_id":"different"});
    assert!(!check(&resource, &moved));
    assert!(!state::matches_live(
        row, app, &resource, &release, target, None, owners
    ));
    assert!(!state::matches_live(
        row,
        app,
        &resource,
        &release,
        target,
        generated,
        &[host.clone(), host.clone()]
    ));
    assert!(super::ordinary(release.clone()).is_err());
    let mut ordinary = release.clone();
    ordinary.private_app = None;
    assert!(super::ordinary(ordinary.clone()).is_ok());
    let mut altered = release.clone();
    altered.private_app.as_mut().unwrap().publisher = sha256("other");
    for changed in [
        ordinary,
        altered,
        ReleaseInfo {
            deployment_id: None,
            ..release.clone()
        },
        ReleaseInfo {
            package: None,
            ..release.clone()
        },
    ] {
        assert!(!state::matches_live(
            row, app, &resource, &changed, target, generated, owners
        ));
    }
    let mut other = release.clone();
    other.workload.routes.clear();
    assert!(!state::matches_live(
        row, app, &resource, &other, target, generated, owners
    ));
}

#[tokio::test]
async fn a_private_decision_is_exact_replayable_and_fenced_by_revocation() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let pool = h.pool();
    let migrations = DeploymentsPlugin::new().migrations().unwrap();
    ever_one_db::apply(pool, &migrations).await.unwrap();
    ever_one_db::apply(pool, &migrations).await.unwrap();
    let workspace = WorkspaceId::new();
    let project = ProjectId::new().to_string();
    let account = AccountId::new();
    let session = SessionId::new();
    sqlx::query("INSERT INTO one_accounts(id) VALUES ($1)")
        .bind(account.to_string())
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO one_workspaces(id,slug,name,owner_account_id) VALUES ($1,'demo','Demo',$2)",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO one_memberships(workspace_id,account_id,role) VALUES ($1,$2,'owner')")
        .bind(workspace.to_string())
        .bind(account.to_string())
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO one_sessions(id,token_hash,account_id,active_workspace_id,expires_at)
        VALUES ($1,'fixture',$2,$3,now()+interval '10 minutes')",
    )
    .bind(session.to_string())
    .bind(account.to_string())
    .bind(workspace.to_string())
    .execute(pool)
    .await
    .unwrap();
    let directory = Arc::new(Directory::default());
    let calls = Arc::new(AtomicUsize::new(0));
    h.register(Pipeline).unwrap();
    h.register(Rollout {
        controller: PrivateApps {
            pool: pool.clone(),
            current: directory.clone(),
            signers: ever_one_deploy_api::pipeline::AppSigners::new(),
            stages: ever_one_deploy_api::pipeline::stages::AppStages::default(),
        },
        operator: Principal::Account { account, session },
        project: project.clone(),
        directory,
        calls: calls.clone(),
    })
    .unwrap();
    let id = h
        .start_with::<Pipeline>(
            Some("res_main"),
            &false,
            StartOptions {
                workspace: Some(workspace),
                created_by: Some(account.to_string()),
                ..StartOptions::default()
            },
        )
        .await
        .unwrap()
        .id;
    sqlx::query("INSERT INTO p_deployments.deployments
        (id,workspace_id,project_id,env,target,status,resource_id,release_id,program_id,created_by,source)
        VALUES ('dpl_test',$1,$2,'development','tgt_host','deploying','res_main','rel_test',$3,$4,'cli')")
        .bind(workspace.to_string()).bind(&project).bind(id.as_str()).bind(account.to_string())
        .execute(pool).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM p_deployments.private_app_claims WHERE revoked_at IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
}
