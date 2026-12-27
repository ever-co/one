//! A-H11-3: the image-registry conformance scenarios against zot (v2.1.23, the minimal image,
//! Apache-2.0, pinned by digest) in a container, configured by [`zot_config`] and trusting the
//! [`certificate`] of a token key made for the run. The registry is opened by this plugin's
//! provider, its grants minted through a [`RegistryTokens`] slot as the `registry` plugin mints
//! them, at its public host `registry.test` while One reaches it at the container's port.
//! Skipped where Docker or the image is missing.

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
    Digest, Flavour, GrantSecret, ImageRegistry, RegistryConfig, RegistryError, RegistryGrant,
    RegistryTokens, RepoScope, TokenMinter,
};
use ever_one_oci::{Client, Distribution, Pusher};
use ever_one_plugin_registry_zot::{
    CAPABILITIES, Storage, ZotSettings, certificate, provider, zot_config,
};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The registry image, pinned (zot v2.1.23, minimal).
const IMAGE: &str = "ghcr.io/project-zot/zot-minimal-linux-amd64@sha256:63384d37f482ab49e112e006dba47855edcac567db247d2be9b0fe6a05da7b33";
/// The registry's public host (references, the tokens' audience, zot's `service`).
const HOST: &str = "registry.test";

fn docker(args: &[&str]) -> Option<Output> {
    Command::new("docker").args(args).output().ok()
}

fn ok(args: &[&str]) -> Option<String> {
    let out = docker(args)?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The token key (PEM), made once per run.
fn key() -> &'static String {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        use aws_lc_rs::encoding::AsDer as _;
        use base64::Engine as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(pair.as_der().unwrap().as_ref())
        )
    })
}

/// Tokens as the `registry` plugin mints them (its minter is the plugin's own).
struct Minter(RsaSigner);

impl TokenMinter for Minter {
    fn mint(
        &self,
        service: &str,
        subject: &str,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let now = OffsetDateTime::now_utc();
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
            "iss": "ever-one",
            "sub": subject,
            "aud": service,
            "iat": issued.unix_timestamp(),
            "nbf": issued.unix_timestamp(),
            "exp": (now + ttl).unix_timestamp(),
            "jti": format!("tok-{}", now.unix_timestamp_nanos()),
            "access": access,
        });
        let token = self
            .0
            .jwt(&claims)
            .map_err(|e| RegistryError::Failed(e.to_string()))?;
        Ok(RegistryGrant {
            registry: service.to_owned(),
            username: subject.to_owned(),
            secret: GrantSecret::Token(token),
            scopes: scopes.to_vec(),
            expires_at: now + ttl,
        })
    }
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

/// The provider's registry under test, an uploader to the same zot, and its container.
struct Host {
    registry: Arc<dyn ImageRegistry>,
    pusher: Pusher,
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

/// zot in its own container, configured as an installation would configure it; `None` without
/// Docker or the image.
async fn zot() -> Option<Host> {
    /// Part of the container's name. The time alone is not enough: two tests of this process may
    /// ask in the same nanosecond.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    ok(&["version", "--format", "{{.Server.Version}}"])?;
    if ok(&["image", "inspect", "--format", "{{.Id}}", IMAGE]).is_none() {
        ok(&["pull", IMAGE])?;
    }
    let name = format!(
        "one-zot-conformance-{}-{:x}-{}",
        std::process::id(),
        OffsetDateTime::now_utc().unix_timestamp_nanos() % (1 << 40),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let config = zot_config(&ZotSettings {
        host: HOST.into(),
        realm: "https://one.test/v1/registry/token".into(),
        certificate_path: "/etc/zot/token.pem".into(),
        port: 5000,
        storage: Storage::Filesystem {
            root: "/var/lib/registry".into(),
        },
    });
    let created = docker(&["create", "--name", &name, "-p", "127.0.0.1::5000", IMAGE])?;
    assert!(
        created.status.success(),
        "docker create: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let container = Container(name.clone());
    let dir = std::env::temp_dir().join(&name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    std::fs::write(dir.join("token.pem"), certificate(key()).unwrap()).unwrap();
    for file in ["config.json", "token.pem"] {
        let copied = docker(&[
            "cp",
            dir.join(file).to_str().unwrap(),
            &format!("{name}:/etc/zot/{file}"),
        ])?;
        assert!(
            copied.status.success(),
            "docker cp {file}: {}",
            String::from_utf8_lossy(&copied.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    let started = docker(&["start", &name])?;
    assert!(
        started.status.success(),
        "docker start: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let port = ok(&["port", &name, "5000"]).expect("a published port");
    let url = port
        .lines()
        .next()
        .and_then(|l| l.rsplit_once(':'))
        .map(|(_, p)| format!("http://127.0.0.1:{p}"))
        .expect("host:port");
    let probe = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..300 {
        if let Ok(r) = probe.get(format!("{url}/v2/")).send().await
            && r.status() == reqwest::StatusCode::UNAUTHORIZED
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(ready, "zot did not start");

    let tokens = registry_tokens();
    let registry = provider(tokens.clone(), Some(url.clone()))
        .open(&RegistryConfig {
            id: "reg_builtin".into(),
            workspace: None,
            provider: "builtin".into(),
            flavour: Flavour::Builtin,
            endpoint: HOST.into(),
            namespace: None,
            credential: None,
            ca_bundle: None,
        })
        .unwrap();
    assert_eq!(registry.endpoint(), HOST);
    assert_eq!(registry.capabilities(), CAPABILITIES);
    // The scenarios' uploads go to the same zot with the same grants.
    let uploads = Distribution::new(
        Client::with_url(reqwest::Client::new(), HOST, &url),
        CAPABILITIES,
        None,
        Arc::new(Granted(tokens)),
    );
    Some(Host {
        registry,
        pusher: Pusher::new(Arc::new(uploads)),
        _container: container,
    })
}

/// The grants of the provider under test, through the same slot.
struct Granted(RegistryTokens);

#[async_trait]
impl ever_one_oci::Grants for Granted {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        self.0.mint(HOST, "ever-one", scopes, ttl)
    }
}

fn registry_tokens() -> RegistryTokens {
    let tokens = RegistryTokens::new();
    tokens
        .install(Arc::new(Minter(RsaSigner::from_pem(key()).unwrap())))
        .unwrap();
    tokens
}

ever_one_image_registry_api::image_registry_conformance!(zot());
