//! Run inside scripts/test-app-registry.py with a fresh, loopback-only
//! registry, the actual workspace recovery path and explicit test slots.
use async_trait::async_trait;
use ever_one_app_release::{Source, publisher_digest, registry::WorkspaceRelease, verify};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{AppSigner, AppSigners};
use ever_one_image_registry_api::{
    Capabilities, ImageRegistry, RegistryError, RegistryGrant, RegistryReader, RegistryReaders,
    RepoScope,
};
use ever_one_oci::{Client, Distribution, Grants};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use time::OffsetDateTime;

struct Fixture {
    workspace: WorkspaceId,
    host: String,
    repository: String,
    pem: String,
    checks: AtomicUsize,
    withdraw_at: AtomicUsize,
    grants: Arc<AtomicUsize>,
}

struct Tokens {
    host: String,
    repository: String,
    grants: Arc<AtomicUsize>,
}

#[async_trait]
impl Grants for Tokens {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        assert_eq!(scopes, [RepoScope::pull(&self.repository)]);
        assert!(ttl <= Duration::from_secs(300));
        self.grants.fetch_add(1, Ordering::SeqCst);
        Ok(RegistryGrant::anonymous(
            self.host.clone(),
            scopes.to_vec(),
            OffsetDateTime::now_utc() + ttl,
        ))
    }
}

#[async_trait]
impl RegistryReader for Fixture {
    async fn open(&self, _: WorkspaceId, _: &str) -> Result<Arc<dyn ImageRegistry>, OneError> {
        Err(OneError::forbidden("expected a registered host"))
    }

    async fn open_by_host(
        &self,
        ws: WorkspaceId,
        host: &str,
    ) -> Result<Option<Arc<dyn ImageRegistry>>, OneError> {
        if self.workspace != ws || self.host != host {
            return Ok(None);
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let client = Client::new(http, host);
        let grants = Tokens {
            host: host.to_owned(),
            repository: self.repository.clone(),
            grants: self.grants.clone(),
        };
        Ok(Some(Arc::new(Distribution::new(
            client,
            Capabilities::default(),
            None,
            Arc::new(grants),
        ))))
    }
}

#[async_trait]
impl AppSigner for Fixture {
    async fn approved(
        &self,
        workspace: WorkspaceId,
        fingerprint: &str,
    ) -> Result<String, OneError> {
        if self.workspace == workspace
            && fingerprint == publisher_digest(&self.pem).unwrap()
            && self.checks.fetch_add(1, Ordering::SeqCst) < self.withdraw_at.load(Ordering::SeqCst)
        {
            return Ok(self.pem.clone());
        }
        Err(OneError::forbidden("publisher not approved"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "scripts/test-app-registry.py supplies a loopback registry and pinned test release"]
async fn restore_registered_package() {
    let host = std::env::var("EVER_TEST_REGISTRY").unwrap();
    let port = host
        .strip_prefix("127.0.0.1:")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    assert_eq!(host, format!("127.0.0.1:{port}"));
    let workspace = WorkspaceId::new();
    let repository = "acme/paper-container";
    let pem = std::fs::read_to_string("publisher.pem").unwrap();
    let source =
        Source::parse("https://github.com/acme/paper-container/releases/tag/v1.0.0").unwrap();
    let attachment = std::fs::read("container.json").unwrap();
    let local = verify(&source, source.tag(), &attachment, &pem).unwrap();
    let signature = std::env::var("EVER_TEST_SIGNATURE").unwrap();
    let package = format!("{host}/{repository}@{}", local.details().digest);
    let signed = format!("{host}/{repository}@{signature}");
    let release = WorkspaceRelease {
        workspace,
        source: &source,
        package: &package,
        signature: &signed,
        attachment: local.envelope_digest(),
        publisher: local.publisher_digest(),
        document: local.document_digest(),
    };
    let fixture = Arc::new(Fixture {
        workspace,
        host: host.clone(),
        repository: repository.into(),
        pem,
        checks: AtomicUsize::new(0),
        withdraw_at: AtomicUsize::new(usize::MAX),
        grants: Arc::default(),
    });
    let registries = RegistryReaders::new();
    let signers = AppSigners::new();
    signers.install(fixture.clone()).unwrap();
    assert!(release.restore(&registries, &signers).await.is_err());
    registries.install(fixture.clone()).unwrap();
    let changed_host = signed.replace("127.0.0.1", "localhost");
    let wrong_repository = signed.replace("paper-container", "paper");
    let tag = format!("{host}/{repository}:latest");
    let other_source = Source::parse("https://github.com/acme/paper-container").unwrap();
    for invalid in [
        WorkspaceRelease {
            workspace: WorkspaceId::new(),
            ..release
        },
        WorkspaceRelease {
            package: &tag,
            ..release
        },
        WorkspaceRelease {
            signature: &changed_host,
            ..release
        },
        WorkspaceRelease {
            signature: &wrong_repository,
            ..release
        },
        WorkspaceRelease {
            signature: &package,
            ..release
        },
        WorkspaceRelease {
            publisher: release.document,
            ..release
        },
        WorkspaceRelease {
            source: &other_source,
            ..release
        },
    ] {
        assert!(invalid.restore(&registries, &signers).await.is_err());
    }
    assert_eq!(fixture.grants.load(Ordering::SeqCst), 0);
    for _ in 0..2 {
        let restored = release.restore(&registries, &signers).await.unwrap();
        assert_eq!(restored.envelope_digest(), release.attachment);
        assert_eq!(restored.details().image, local.details().image);
    }
    assert_eq!(fixture.grants.load(Ordering::SeqCst), 2);
    let wrong_tag =
        Source::parse("https://github.com/acme/paper-container/releases/tag/v2.0.0").unwrap();
    for invalid in [
        WorkspaceRelease {
            attachment: release.document,
            ..release
        },
        WorkspaceRelease {
            document: release.attachment,
            ..release
        },
        WorkspaceRelease {
            source: &wrong_tag,
            ..release
        },
    ] {
        assert!(invalid.restore(&registries, &signers).await.is_err());
    }
    fixture.checks.store(0, Ordering::SeqCst);
    fixture.withdraw_at.store(1, Ordering::SeqCst);
    assert!(release.restore(&registries, &signers).await.is_err());
    assert_eq!(fixture.checks.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.grants.load(Ordering::SeqCst), 6);
    assert!(release.restore(&registries, &signers).await.is_err());
    assert_eq!(fixture.grants.load(Ordering::SeqCst), 6);
    #[cfg(all(
        feature = "plugin-app-gateway",
        feature = "plugin-target-node",
        feature = "plugin-app-document",
        feature = "plugin-resources",
        feature = "plugin-deployments",
        feature = "plugin-compute",
        feature = "plugin-deploy-fake",
        feature = "plugin-hello",
        feature = "plugin-approvals"
    ))]
    if std::env::var("EVER_TEST_APP_DEPLOYMENT").as_deref() == Ok("1") {
        crate::e2e::app_bundle::exercise(&fixture.pem, release, |ws| {
            Arc::new(Fixture {
                workspace: ws,
                host,
                repository: repository.into(),
                pem: fixture.pem.clone(),
                checks: AtomicUsize::new(0),
                withdraw_at: AtomicUsize::new(usize::MAX),
                grants: Arc::default(),
            })
        })
        .await;
        eprintln!("private App controller confirmed");
    }
}
