//! Test-only signed releases and independently controlled approval decisions.
use super::{Approval, Authority};
use crate::{Authenticated, Source, seal, verify};
use anyhow::Result;
use async_trait::async_trait;
use ever_app_package::{PackageBuild, PackageForm, PackageInput, write_package};
use ever_one_app_gateway_api::{
    AppProbes, AppPublisher, AppRef, AppRoute, AppState, GatewayApps, GatewayWish, Published,
    apps::{ReleaseReview, ReviewedApp},
    fake::FakeGateway,
};
use ever_one_core::OneError;
use ever_one_deploy_api::workload::sha256;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Build a new signed release and verify it through the public entry point.
///
/// # Errors
/// A bad document, packaging or signing failure.
pub fn container(document: &str) -> Result<Authenticated> {
    let repo = "https://github.com/acme/notes";
    let (key, pem) = ever_one_crypto::ecdsa::generate_p256()?;
    let bytes = signed_container(document, &key)?;
    verify(&Source::parse(repo)?, None, &bytes, &pem)
}

/// Build the signed bytes for a publisher selected by an integration test.
///
/// # Errors
/// A bad document, packaging or signing failure.
pub fn signed_container(document: &str, key: &[u8]) -> Result<Vec<u8>> {
    let repo = "https://github.com/acme/notes";
    let digest = sha256("notes");
    let image = format!("registry.example.com/notes@{digest}");
    let package = write_package(PackageInput {
        name: "notes",
        version: "1.0.0",
        form: PackageForm::Container,
        commit: Some("0123456789abcdef0123456789abcdef01234567"),
        build: PackageBuild {
            strategy: "app".into(),
            adapter: None,
            repeatable: true,
            cleared: None,
        },
        marks: vec![],
        spec: document.as_bytes(),
        worker: vec![],
        assets: vec![],
        migrations: vec![],
        tools: None,
        image: Some(&digest),
    })
    .map_err(|_| anyhow::anyhow!("could not write test container"))?;
    seal(&package, repo, "v1.0.0", Some(&image), key)
}

/// Fixture with a signed role and readiness path.
#[must_use]
pub fn document(port: u16, path: &str) -> String {
    format!(
        "version: 2
kind: app
name: notes
spec:
  appSpecVersion: 2
  build:
    strategy: dockerfile
  runtime:
    form: container
  components:
    - name: web
      role: web
      port: {port}
      probes:
        readiness:
          http: {path}
  access:
    default: members
    roles:
      - name: editor
        description: Edit a note
"
    )
}

/// Small digest journal for adapters tested without the controller database.
/// The assembled server suite covers the real storage and attempt fences.
#[derive(Default)]
pub struct Journal {
    observed: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
}

use ever_one_deploy_api::pipeline::stages::{Attempt, Facts, Operation, StageError, StageJournal};

#[async_trait]
impl StageJournal for Journal {
    async fn begin(&self, op: &Operation<'_>) -> Result<Attempt, OneError> {
        let observed = self
            .observed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(op.key)
            .cloned();
        Ok(Attempt {
            generation: 1,
            observed,
        })
    }
    async fn finish(
        &self,
        op: &Operation<'_>,
        _: &Attempt,
        result: Result<&Facts, &StageError>,
    ) -> Result<(), OneError> {
        if let Ok(facts) = result {
            self.observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(op.key.to_owned(), facts.digest.clone());
        }
        Ok(())
    }
}

/// The authority uses the approved hash, independently of gateway rights.
#[derive(Clone)]
pub struct Permit {
    hash: String,
    valid: Arc<AtomicBool>,
    rights: Arc<AtomicBool>,
    question: Option<String>,
    approved: Approval,
    gateway: FakeGateway,
    version: Arc<std::sync::atomic::AtomicU64>,
}

impl Permit {
    /// Hold a copy of the specific approved proposal, initially without any additional rights.
    #[must_use]
    pub fn new(approval: &Approval, question: bool) -> Self {
        let gateway = FakeGateway::new();
        gateway.allow_probes(&[&approval.route.check_paths[0]]);
        Self {
            hash: approval.hash(),
            approved: approval.clone(),
            valid: Arc::new(AtomicBool::new(true)),
            rights: Arc::new(AtomicBool::new(false)),
            question: question.then(|| "ask_test".into()),
            gateway,
            version: Arc::default(),
        }
    }
    /// In-memory gateway for checking results.
    #[must_use]
    pub const fn gateway(&self) -> &FakeGateway {
        &self.gateway
    }
    /// Supply the scoped publisher.
    ///
    /// # Errors
    /// Registration failed.
    pub fn publishers(&self) -> Result<GatewayApps, OneError> {
        let apps = GatewayApps::new();
        apps.install(Arc::new(self.clone()))?;
        Ok(apps)
    }
    /// Grant this proposal's extra rights.
    pub fn grant(&self) {
        self.rights.store(true, Ordering::SeqCst);
    }
    /// Simulate loss of the deployment lease.
    pub fn expire(&self) {
        self.valid.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl Authority for Permit {
    async fn check(&self, scope: &Approval) -> Result<(), OneError> {
        if self.valid.load(Ordering::SeqCst) && scope.hash() == self.hash {
            Ok(())
        } else {
            Err(OneError::forbidden("stale placement"))
        }
    }
}

#[async_trait]
impl AppPublisher for Permit {
    async fn review(
        &self,
        route: &AppRoute,
        review: ReleaseReview,
    ) -> Result<ReviewedApp, OneError> {
        if route != &self.approved.route
            || review.package != self.approved.package
            || review.envelope != self.approved.envelope
            || review.program != self.approved.program
            || review.environment_id != self.approved.subject.environment
        {
            return Err(OneError::forbidden("incorrect review"));
        }
        Ok(ReviewedApp {
            publishers: self.publishers()?,
            request: self.question.clone(),
        })
    }
    async fn private_probes(&self, wish: &GatewayWish) -> Result<AppProbes, OneError> {
        if wish != &self.approved.gateway
            || (self.question.is_some() && !self.rights.load(Ordering::SeqCst))
        {
            return Err(OneError::forbidden("rights pending"));
        }
        let probes = AppProbes::new();
        probes.install(Arc::new(self.gateway.clone()))?;
        Ok(probes)
    }
    async fn publish(
        &self,
        route: &AppRoute,
        approval: Option<&str>,
    ) -> Result<Published, OneError> {
        if approval != self.question.as_deref() || route != &self.approved.route {
            return Err(OneError::forbidden("scope mismatch"));
        }
        let published = self.gateway.publish(route, approval).await?;
        if let Published::Accepted { version } = published {
            self.version.store(version, Ordering::SeqCst);
        }
        Ok(published)
    }
    async fn private_confirmation(&self, wish: &GatewayWish) -> Result<Option<u64>, OneError> {
        if wish != &self.approved.gateway {
            return Err(OneError::forbidden("wrong gateway"));
        }
        let v = self.version.load(Ordering::SeqCst);
        match self.gateway.app(&self.approved.route.app) {
            None if v == 0 => Ok(None),
            Some(r) if r == self.approved.route && v > 0 => Ok(Some(v)),
            _ => Err(OneError::conflict("unexpected publication")),
        }
    }
    async fn withdraw(&self, _: &AppRef, _: u16) -> Result<(), OneError> {
        Err(OneError::forbidden("withdraw"))
    }
    async fn told(&self, _: &AppRef, _: AppState) -> Result<(), OneError> {
        Err(OneError::forbidden("state"))
    }
}
