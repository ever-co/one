//! A-H11-3 (OCI): the image-registry conformance scenarios against a CNCF Distribution registry
//! (v3.1.2, Apache-2.0, pinned by digest) in a container, the generic stand-in: basic
//! authentication from an htpasswd file, deletes enabled. The registry is opened by this plugin's
//! provider with a sealed-row credential as a workspace's registry would be; on this machine,
//! so with the operator's `allow_private`. Skipped where Docker or the image is missing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions and the skip notice in tests are the point"
)]

use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_image_registry_api::conformance::{ScriptedRegistry, TestImage};
use ever_one_image_registry_api::{
    Credential, Digest, Flavour, GrantSecret, ImageRegistry, Reference, RegistryConfig,
    RegistryError, RegistryGrant, RepoScope,
};
use ever_one_oci::{Client, Distribution, Pusher};
use ever_one_plugin_registry_oci::{capabilities, provider};
use time::OffsetDateTime;

/// The registry image, pinned.
const IMAGE: &str =
    "registry:3.1.2@sha256:82f6ff4a7f982960c8aa51617fea3aabc485df6e55cce80d22deb1de36f1bc3c";
/// The account the htpasswd file holds.
const USER: &str = "one-conformance";
/// Its password (made for this test container only).
const PASSWORD: &str = "conformance-only-password";

fn docker(args: &[&str]) -> Option<Output> {
    Command::new("docker").args(args).output().ok()
}

fn ok(args: &[&str]) -> Option<String> {
    let out = docker(args)?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The registry's container, removed when dropped (its last lines printed when a test failed).
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(logs) = docker(&["logs", "--tail", "30", &self.0])
        {
            eprintln!(
                "the registry's last lines:\n{}{}",
                String::from_utf8_lossy(&logs.stdout),
                String::from_utf8_lossy(&logs.stderr)
            );
        }
        let _ = docker(&["rm", "-f", &self.0]);
    }
}

/// The account's grants for the uploads, as the provider's own are.
struct Standing;

#[async_trait]
impl ever_one_oci::Grants for Standing {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        Ok(RegistryGrant {
            registry: String::new(),
            username: USER.into(),
            secret: GrantSecret::Password(PASSWORD.into()),
            scopes: scopes.to_vec(),
            expires_at: OffsetDateTime::now_utc() + ttl,
        })
    }
}

/// The provider's registry under test, an uploader to the same registry, and its container.
struct Host {
    registry: Arc<dyn ImageRegistry>,
    pusher: Pusher,
    endpoint: String,
    _container: Container,
}

#[async_trait]
impl ScriptedRegistry for Host {
    fn registry(&self) -> Arc<dyn ImageRegistry> {
        Arc::clone(&self.registry)
    }

    async fn push_image(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        tag: &str,
        image: &TestImage,
    ) -> Result<Digest, RegistryError> {
        self.pusher.push_image(grant, repository, tag, image).await
    }

    async fn push_referrer(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        subject: &Digest,
        artifact_type: &str,
    ) -> Result<Digest, RegistryError> {
        self.pusher
            .push_referrer(grant, repository, subject, artifact_type)
            .await
    }
}

/// The registry's row as a workspace would add it.
fn row(endpoint: &str, password: &str) -> RegistryConfig {
    RegistryConfig {
        id: "reg_conformance".into(),
        workspace: None,
        provider: "oci".into(),
        flavour: Flavour::Generic,
        endpoint: endpoint.into(),
        namespace: None,
        credential: Some(Credential {
            username: USER.into(),
            secret: password.into(),
        }),
        ca_bundle: None,
    }
}

/// Distribution with basic authentication in its own container; `None` without Docker or the
/// image.
async fn distribution() -> Option<Host> {
    /// Part of the container's name. The time alone is not enough: two tests of this process may
    /// ask in the same nanosecond.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    ok(&["version", "--format", "{{.Server.Version}}"])?;
    if ok(&["image", "inspect", "--format", "{{.Id}}", IMAGE]).is_none() {
        ok(&["pull", IMAGE])?;
    }
    let name = format!(
        "one-registry-oci-conformance-{}-{:x}-{}",
        std::process::id(),
        OffsetDateTime::now_utc().unix_timestamp_nanos() % (1 << 40),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let env = [
        "REGISTRY_AUTH=htpasswd",
        "REGISTRY_AUTH_HTPASSWD_REALM=one-conformance",
        "REGISTRY_AUTH_HTPASSWD_PATH=/etc/distribution/htpasswd",
        "REGISTRY_STORAGE_DELETE_ENABLED=true",
        "REGISTRY_LOG_LEVEL=info",
    ];
    let mut create = vec!["create", "--name", &name, "-p", "127.0.0.1::5000"];
    for e in env {
        create.extend(["-e", e]);
    }
    create.push(IMAGE);
    let created = docker(&create)?;
    assert!(
        created.status.success(),
        "docker create: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let container = Container(name.clone());
    let dir = std::env::temp_dir().join(&name);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("htpasswd");
    let hash = bcrypt::hash(PASSWORD, 5).unwrap();
    std::fs::write(&file, format!("{USER}:{hash}\n")).unwrap();
    let copied = docker(&[
        "cp",
        file.to_str().unwrap(),
        &format!("{name}:/etc/distribution/htpasswd"),
    ])?;
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        copied.status.success(),
        "docker cp: {}",
        String::from_utf8_lossy(&copied.stderr)
    );
    let started = docker(&["start", &name])?;
    assert!(
        started.status.success(),
        "docker start: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let port = ok(&["port", &name, "5000"]).expect("a published port");
    let endpoint = port
        .lines()
        .next()
        .and_then(|l| l.rsplit_once(':'))
        .map(|(_, p)| format!("127.0.0.1:{p}"))
        .expect("host:port");
    let probe = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..300 {
        if let Ok(r) = probe.get(format!("http://{endpoint}/v2/")).send().await
            && r.status() == reqwest::StatusCode::UNAUTHORIZED
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(ready, "the registry did not start");

    let registry = provider(true).open(&row(&endpoint, PASSWORD)).unwrap();
    assert_eq!(registry.endpoint(), endpoint);
    let uploads = Distribution::new(
        Client::new(reqwest::Client::new(), &endpoint),
        capabilities(Flavour::Generic).unwrap(),
        None,
        Arc::new(Standing),
    );
    Some(Host {
        registry,
        pusher: Pusher::new(Arc::new(uploads)),
        endpoint,
        _container: container,
    })
}

ever_one_image_registry_api::image_registry_conformance!(distribution());

/// A wrong password is the registry's refusal (`Denied`), and so is no credential at all.
#[tokio::test]
async fn the_registry_refuses_a_wrong_password_and_no_credential() {
    let Some(host) = distribution().await else {
        eprintln!("registry-oci: no Docker or image; skipping");
        return;
    };
    let repository = "conformance/refused";
    let grant = host
        .registry
        .push_grant(repository, Duration::from_secs(60))
        .await
        .unwrap();
    host.push_image(
        &grant,
        repository,
        "v1",
        &TestImage {
            platforms: vec!["linux/amd64".parse().unwrap()],
            salt: "refused".into(),
        },
    )
    .await
    .unwrap();
    let reference = Reference::by_tag(&host.endpoint, repository, "v1").unwrap();
    assert!(
        host.registry.resolve(&grant, &reference).await.is_ok(),
        "control"
    );

    let wrong = provider(true)
        .open(&row(&host.endpoint, "not-the-password"))
        .unwrap();
    let grant = wrong
        .pull_grant(repository, Duration::from_secs(60))
        .await
        .unwrap();
    let refused = wrong.resolve(&grant, &reference).await;
    assert!(
        matches!(refused, Err(RegistryError::Denied(_))),
        "{refused:?}"
    );

    let mut anonymous_row = row(&host.endpoint, PASSWORD);
    anonymous_row.credential = None;
    let anonymous = provider(true).open(&anonymous_row).unwrap();
    let grant = anonymous
        .pull_grant(repository, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(grant.is_anonymous());
    let refused = anonymous.resolve(&grant, &reference).await;
    assert!(
        matches!(refused, Err(RegistryError::Denied(_))),
        "{refused:?}"
    );
}
