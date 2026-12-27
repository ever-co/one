//! A-H11-3: the image-registry conformance scenarios against a Distribution registry
//! (`registry:3.1.2`, Apache-2.0) in a container, with token authentication. Every grant is an
//! RS256 token signed with a key made for the run (`ever-one-crypto`'s `RsaSigner`, the token
//! server's signer) and the registry trusts that key's certificate, so the key id One writes is
//! checked too. Skipped where Docker or the image is missing.
//!
//! Distribution 3.1.2 deletes manifests (when told to) and lists tags; it has no referrers API.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions and the skip notice in tests are the point"
)]

use std::process::{Command, Output};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_crypto::RsaSigner;
use ever_one_image_registry_api::conformance::{ScriptedRegistry, TestImage};
use ever_one_image_registry_api::{
    Capabilities, Digest, GrantSecret, ImageRegistry, RegistryError, RegistryGrant, RepoScope,
};
use ever_one_oci::{Client, Distribution, Grants, Pusher};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The registry image, pinned.
const IMAGE: &str =
    "registry:3.1.2@sha256:82f6ff4a7f982960c8aa51617fea3aabc485df6e55cce80d22deb1de36f1bc3c";
/// The service name tokens are minted for (their audience).
const SERVICE: &str = "registry.test";
/// The tokens' issuer.
const ISSUER: &str = "ever-one";

fn docker(args: &[&str]) -> Option<Output> {
    Command::new("docker").args(args).output().ok()
}

fn ok(args: &[&str]) -> Option<String> {
    let out = docker(args)?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The token key (PEM) and its self-signed certificate, made once per run.
fn key() -> &'static (String, String) {
    static KEY: OnceLock<(String, String)> = OnceLock::new();
    KEY.get_or_init(|| {
        use aws_lc_rs::encoding::AsDer as _;
        use base64::Engine as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        let der = pair.as_der().unwrap();
        let body = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            lines.join("\n")
        );
        let signing =
            rcgen::KeyPair::from_pem_and_sign_algo(&pem, &rcgen::PKCS_RSA_SHA256).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["ever-one-token".to_owned()])
            .unwrap()
            .self_signed(&signing)
            .unwrap();
        (pem, cert.pem())
    })
}

/// The registry's container, removed when dropped.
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

/// Grants minted as the token server mints them.
struct Minted {
    signer: RsaSigner,
    endpoint: String,
}

#[async_trait]
impl Grants for Minted {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let now = OffsetDateTime::now_utc();
        let expires_at = now + ttl;
        let issued = now - time::Duration::seconds(30);
        let access: Vec<Value> = scopes
            .iter()
            .map(|s| {
                json!({
                    "type": "repository",
                    "name": s.repository,
                    "actions": s.actions.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
                })
            })
            .collect();
        let claims = json!({
            "iss": ISSUER,
            "sub": "conformance",
            "aud": SERVICE,
            "iat": issued.unix_timestamp(),
            "nbf": issued.unix_timestamp(),
            "exp": expires_at.unix_timestamp(),
            "jti": format!("tok-{}", now.unix_timestamp_nanos()),
            "access": access,
        });
        let token = self
            .signer
            .jwt(&claims)
            .map_err(|e| RegistryError::Failed(e.to_string()))?;
        Ok(RegistryGrant {
            registry: self.endpoint.clone(),
            username: "conformance".into(),
            secret: GrantSecret::Token(token),
            scopes: scopes.to_vec(),
            expires_at,
        })
    }
}

/// A registry under test and its container.
struct Host {
    pusher: Pusher,
    _container: Container,
}

#[async_trait]
impl ScriptedRegistry for Host {
    fn registry(&self) -> Arc<dyn ImageRegistry> {
        self.pusher.registry()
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

/// A Distribution registry with token authentication, in its own container; `None` without
/// Docker or the image.
async fn distribution() -> Option<Host> {
    /// Part of the container's name. The time alone is not enough: two tests of this process may
    /// ask in the same nanosecond.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    ok(&["version", "--format", "{{.Server.Version}}"])?;
    if ok(&["image", "inspect", "--format", "{{.Id}}", IMAGE]).is_none() {
        ok(&["pull", IMAGE])?;
    }
    let (pem, cert) = key();
    let name = format!(
        "one-oci-conformance-{}-{:x}-{}",
        std::process::id(),
        OffsetDateTime::now_utc().unix_timestamp_nanos() % (1 << 40),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let env = [
        "REGISTRY_AUTH=token".to_owned(),
        "REGISTRY_AUTH_TOKEN_REALM=http://127.0.0.1:9/v1/registry/token".to_owned(),
        format!("REGISTRY_AUTH_TOKEN_SERVICE={SERVICE}"),
        format!("REGISTRY_AUTH_TOKEN_ISSUER={ISSUER}"),
        "REGISTRY_AUTH_TOKEN_ROOTCERTBUNDLE=/etc/distribution/token.pem".to_owned(),
        "REGISTRY_STORAGE_DELETE_ENABLED=true".to_owned(),
        "REGISTRY_LOG_LEVEL=info".to_owned(),
    ];
    let mut create = vec!["create", "--name", &name, "-p", "127.0.0.1::5000"];
    for e in &env {
        create.extend(["-e", e.as_str()]);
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
    let cert_path = dir.join("token.pem");
    std::fs::write(&cert_path, cert).unwrap();
    let copied = docker(&[
        "cp",
        cert_path.to_str().unwrap(),
        &format!("{name}:/etc/distribution/token.pem"),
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
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let mut ready = false;
    for _ in 0..300 {
        if let Ok(r) = http.get(format!("http://{endpoint}/v2/")).send().await
            && r.status() == reqwest::StatusCode::UNAUTHORIZED
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if !ready {
        let logs = docker(&["logs", "--tail", "40", &name]).map(|o| {
            String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
        });
        panic!("the registry did not start: {logs:?}");
    }
    let grants = Arc::new(Minted {
        signer: RsaSigner::from_pem(pem).unwrap(),
        endpoint: endpoint.clone(),
    });
    let capabilities = Capabilities {
        delete: true,
        referrers: false,
        token_auth: true,
        webhooks: false,
        tag_listing: true,
        scoped_grants: true,
    };
    let registry = Distribution::new(Client::new(http, &endpoint), capabilities, None, grants);
    Some(Host {
        pusher: Pusher::new(Arc::new(registry)),
        _container: container,
    })
}

ever_one_image_registry_api::image_registry_conformance!(distribution());

/// A token for another audience, or signed with another key, is refused: the registry checks
/// what One signs (control: the right token reads).
#[tokio::test]
async fn the_registry_checks_the_tokens_signature_and_audience() {
    let Some(host) = distribution().await else {
        eprintln!("no Docker: skipping");
        return;
    };
    let registry = host.registry();
    let grant = registry
        .push_grant("checks/web", Duration::from_secs(60))
        .await
        .unwrap();
    let image = TestImage {
        platforms: vec!["linux/amd64".parse().unwrap()],
        salt: "checks".into(),
    };
    host.push_image(&grant, "checks/web", "v1", &image)
        .await
        .unwrap();
    let reference =
        ever_one_image_registry_api::Reference::by_tag(registry.endpoint(), "checks/web", "v1")
            .unwrap();
    registry.resolve(&grant, &reference).await.unwrap();

    let other_key = {
        use aws_lc_rs::encoding::AsDer as _;
        use base64::Engine as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(pair.as_der().unwrap().as_ref())
        )
    };
    let forged = Minted {
        signer: RsaSigner::from_pem(&other_key).unwrap(),
        endpoint: registry.endpoint().to_owned(),
    }
    .grant(&[RepoScope::pull("checks/web")], Duration::from_secs(60))
    .await
    .unwrap();
    assert!(
        matches!(
            registry.resolve(&forged, &reference).await,
            Err(RegistryError::Denied(_))
        ),
        "another key"
    );

    let mut elsewhere = grant.clone();
    let GrantSecret::Token(token) = &grant.secret else {
        unreachable!()
    };
    let signer = RsaSigner::from_pem(&key().0).unwrap();
    let (_, payload) = {
        let mut parts = token.split('.');
        (parts.next(), parts.next().unwrap())
    };
    let mut claims: Value = serde_json::from_slice(
        &base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, payload)
            .unwrap(),
    )
    .unwrap();
    claims["aud"] = json!("another.registry");
    elsewhere.secret = GrantSecret::Token(signer.jwt(&claims).unwrap());
    assert!(
        matches!(
            registry.resolve(&elsewhere, &reference).await,
            Err(RegistryError::Denied(_))
        ),
        "another audience"
    );
}
