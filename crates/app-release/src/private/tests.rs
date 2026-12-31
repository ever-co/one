use super::testing::{Permit, container, document};
use super::*;
use async_trait::async_trait;
use ever_one_app_gateway_api::{AppProbes, GatewayApps, Published};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::TargetError;
use std::sync::Arc;

struct Placement {
    app: AppRef,
    subject: Subject,
    target: TargetRow,
    wish: GatewayWish,
}

impl Placement {
    fn new() -> Self {
        let workspace = WorkspaceId::new();
        let mut target = TargetRow::new("tgt_host", TargetKind::Node, "test");
        target.workspace = Some(workspace);
        target.health = TargetHealth::Healthy;
        Self {
            app: AppRef {
                workspace,
                app: "app_notes".into(),
                environment: "development".into(),
            },
            subject: Subject::new(
                workspace,
                ever_one_core::ProjectId::new().to_string(),
                "env_test",
                "res_main",
            ),
            target,
            wish: GatewayWish {
                workspace,
                gateway: "gtw_test".into(),
                target: "tgt_host".into(),
                home_host: "apps.example.org".into(),
                form: Form::Server,
                place: Place::Yours,
                mode: GatewayMode::On,
                digest: sha256("gateway"),
                policy_key: json!({"kty":"EC"}),
            },
        }
    }

    fn destination(&self) -> Destination<'_> {
        Destination {
            wish: &self.wish,
            target: &self.target,
            subject: &self.subject,
            app: &self.app,
            name: "notes",
            host: "notes.example.org",
            program: "prg_install",
        }
    }
}

struct Plan(Option<Permit>);
#[async_trait]
impl Target for Plan {
    fn upstream(&self) -> AppUpstream {
        AppUpstream::Port(8080)
    }
    fn fingerprint(&self) -> String {
        sha256("test plan")
    }
    async fn stage(&self) -> Result<(), TargetError> {
        Ok(())
    }
    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        _: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        if let Some(permit) = &self.0 {
            permit.expire();
        }
        publishers
            .get()
            .map_err(|_| TargetError::Invalid("slot".into()))?
            .publish(route, request)
            .await
            .map_err(|_| TargetError::Invalid("authority".into()))
    }
}

#[test]
fn original_signature_is_rechecked_against_the_current_workspace_key() -> Result<()> {
    let d = Placement::new();
    let (key, pem) = ever_one_crypto::ecdsa::generate_p256()?;
    let (_, other) = ever_one_crypto::ecdsa::generate_p256()?;
    let bytes = testing::signed_container(&document(8080, "/ready"), &key)?;
    let source = crate::Source::parse("https://github.com/acme/notes")?;
    let mut verified = crate::verify(&source, None, &bytes, &pem)?;
    let original = verified
        .private_container(d.destination())?
        .bind(Plan(None))?;
    let proof = original.publisher_proof();
    proof.recheck(original.proposal(), &pem)?;
    assert!(proof.recheck(original.proposal(), &other).is_err());
    let mut changed = original.proposal().clone();
    changed.rendered = sha256("other");
    assert!(proof.recheck(&changed, &pem).is_err());
    // Simulate corrupted retained evidence. Every identity and the decision
    // hash still agree, but a check of only the fingerprint would miss this.
    verified.signature = bytes::Bytes::from_static(b"damaged");
    let broken = verified
        .private_container(d.destination())?
        .bind(Plan(None))?;
    assert_eq!(original.proposal().hash(), broken.proposal().hash());
    assert!(
        broken
            .publisher_proof()
            .recheck(broken.proposal(), &pem)
            .is_err()
    );
    Ok(())
}

#[test]
fn signed_process_host_and_policy_are_derived_once() -> Result<()> {
    let d = Placement::new();
    let release = container(&document(8080, "/ready"))?;
    let proposal = release.private_container(d.destination())?;
    let workload = proposal.workload();
    assert_eq!(
        workload.processes[0].image.reference(),
        release.details().image.as_deref().unwrap_or_default()
    );
    assert_eq!(workload.routes[0].hosts, ["notes.example.org"]);
    let plan = proposal.bind(Plan(None))?;
    let scope = plan.proposal();
    assert_eq!(scope.route.access.roles, ["editor"]);
    assert_eq!(scope.route.access.default, DefaultAccess::Members);
    assert_eq!(scope.route.check_paths, ["/ready"]);
    assert_eq!(scope.publisher, release.publisher_digest());
    assert_eq!(scope.package, release.details().digest);
    assert_eq!(scope.envelope, release.envelope_digest());
    assert_eq!(scope.document, release.document_digest());
    assert_eq!(
        release
            .private_container(d.destination())?
            .bind(Plan(None))?
            .proposal()
            .hash(),
        scope.hash()
    );
    for mutate in [
        |a: &mut Approval| a.route.host.push_str(".other"),
        |a: &mut Approval| a.image.push('x'),
        |a: &mut Approval| a.route.access.roles.push("billing".into()),
        |a: &mut Approval| a.gateway.digest = sha256("other"),
        |a: &mut Approval| a.placement = sha256("other"),
        |a: &mut Approval| a.rendered = sha256("other"),
        |a: &mut Approval| a.subject.environment.push('2'),
        |a: &mut Approval| a.publisher = sha256("other"),
        |a: &mut Approval| a.program.push('2'),
        |a: &mut Approval| a.route.check_paths[0].push('2'),
        |a: &mut Approval| a.gateway.policy_key = json!({"kid":"replacement"}),
    ] {
        let mut other = scope.clone();
        mutate(&mut other);
        assert_ne!(other.hash(), scope.hash());
    }
    Ok(())
}

#[test]
fn no_silent_downgrade_of_the_document_or_placement() -> Result<()> {
    let mut d = Placement::new();
    let text = document(8080, "/ready");
    for bad in [
        text.replace("members", "public"),
        text.replace("port: 8080", "port: 8080\n      command: [unsafe]"),
        text.replace("port: 8080", "port: 8080\n      replicas: 0"),
        text.replace("http: /ready", "tcp: true"),
        format!("{text}  ai:\n    classes: [{{name: chat, purpose: Answer questions}}]\n"),
    ] {
        let release = container(&bad)?;
        assert!(release.private_container(d.destination()).is_err());
    }
    let release = container(&text)?;
    let mut wrong = d.destination();
    wrong.host = &d.wish.home_host;
    assert!(release.private_container(wrong).is_err());
    let mut wrong = d.destination();
    wrong.name = "renamed";
    assert!(release.private_container(wrong).is_err());
    let real_project = std::mem::replace(&mut d.subject.project, "prj_1".into());
    assert!(release.private_container(d.destination()).is_err());
    d.subject.project = real_project;
    d.subject.workspace = WorkspaceId::new();
    assert!(release.private_container(d.destination()).is_err());
    d.subject.workspace = d.app.workspace;
    d.target.kind = TargetKind::Gitops;
    assert!(release.private_container(d.destination()).is_err());
    d.target.kind = TargetKind::Node;
    d.target.health = TargetHealth::Unreachable;
    assert!(release.private_container(d.destination()).is_err());
    d.target.health = TargetHealth::Healthy;
    d.app.workspace = WorkspaceId::new();
    assert!(release.private_container(d.destination()).is_err());
    Ok(())
}

#[tokio::test]
async fn placement_and_rights_are_independent_and_loss_during_checks_blocks_publication()
-> Result<()> {
    let mut d = Placement::new();
    let release = container(&document(8080, "/ready"))?;
    let plan = release
        .private_container(d.destination())?
        .bind(Plan(None))?;
    let permit = Permit::new(plan.proposal(), true);
    let apps = permit.publishers()?;
    d.target.config = json!({"server":"reassigned"});
    let other = release
        .private_container(d.destination())?
        .bind(Plan(None))?;
    assert!(other.review(Arc::new(permit.clone()), &apps).await.is_err());
    d.target.config = Placement::new().target.config;
    let pending = release
        .private_container(d.destination())?
        .bind(Plan(Some(permit.clone())))?
        .review(Arc::new(permit.clone()), &apps)
        .await?;
    assert_eq!(pending.question(), Some("ask_test"));
    assert!(pending.stage().await.is_err());
    permit.grant();
    assert!(pending.stage().await?.promote().await.is_err());
    assert!(permit.gateway().app(&d.app).is_none());
    Ok(())
}
