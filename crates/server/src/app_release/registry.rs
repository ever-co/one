//! Explicit OCI destinations for signed Apps. Keep grants and errors local
//! to this transport. Never consult a login store or repository settings.
mod transport;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use ever_one_app_release::{detached, records};
use ever_one_image_registry_api::{Digest, MAX_GRANT_TTL, Reference, RegistryGrant, RepoScope};
use ever_one_oci::{Client, UrlCheck};
use serde_json::{Value, json};
use time::OffsetDateTime;
use transport::Stored;

use super::{Source, read_file};

#[derive(Debug, clap::Args)]
pub(super) struct Access {
    /// OCI repository HOST/PATH. Older registries use the standard digest-derived discovery tag.
    #[arg(long, value_name = "HOST/PATH")]
    pub registry: Option<String>,
    /// Include these signed packing records in this publication.
    #[arg(long, requires = "registry", value_name = "FILE")]
    records_file: Option<PathBuf>,
    /// Private file containing a short-lived One registry grant for this exact repository.
    #[arg(long, requires = "registry", value_name = "FILE")]
    registry_grant_file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub(super) struct Pull {
    /// Fetch by --digest from an OCI repository instead of GitHub or a file.
    #[arg(long,value_name="HOST/PATH",requires_all=["publisher_key","digest"],conflicts_with="release_file")]
    pub registry: Option<String>,
    /// Private file containing a short-lived One registry pull grant.
    #[arg(long, requires = "registry", value_name = "FILE")]
    registry_grant_file: Option<PathBuf>,
    /// Select this exact OCI signature manifest if several match.
    #[arg(long, requires = "registry", value_name = "SHA256")]
    signature_digest: Option<String>,
}

fn sha256(raw: &str) -> Result<Digest> {
    let d = raw
        .parse::<Digest>()
        .map_err(|_| anyhow::anyhow!("expected a sha256 digest"))?;
    ensure!(
        d.algorithm() == "sha256" && d.to_string() == raw,
        "expected a canonical sha256 digest"
    );
    Ok(d)
}

fn reference(name: &str, pin: &str) -> Result<Reference> {
    let (registry, path) = name
        .split_once('/')
        .context("use --registry HOST/PATH without a tag or digest")?;
    let reference = Reference::by_digest(registry, path, sha256(pin)?)
        .map_err(|_| anyhow::anyhow!("invalid registry destination, use HOST/PATH"))?;
    ensure!(
        reference.name() == name && (registry.contains(['.', ':']) || registry == "localhost"),
        "use a canonical, fully qualified registry name and repository path"
    );
    Ok(reference)
}

fn grant(file: Option<&Path>, reference: &Reference, push: bool) -> Result<Option<RegistryGrant>> {
    let Some(file) = file else { return Ok(None) };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = file.symlink_metadata()?;
        // The low six mode bits are permissions for group and others.
        ensure!(
            meta.is_file() && meta.mode().trailing_zeros() >= 6 && meta.nlink() == 1,
            "use a private registry grant file with mode 0600"
        );
    }
    let grant: RegistryGrant = serde_json::from_slice(&read_file(file, 16 * 1024)?)
        .map_err(|_| anyhow::anyhow!("invalid registry grant"))?;
    let now = OffsetDateTime::now_utc();
    let expected = if push {
        RepoScope::push(reference.repository())
    } else {
        RepoScope::pull(reference.repository())
    };
    ensure!(
        grant.registry == reference.registry()
            && grant.scopes == [expected]
            && !grant.expired(now)
            && grant.expires_at <= now + MAX_GRANT_TTL
            && !grant.secret.expose().is_empty(),
        "require a current registry grant for just this host, repository and operation, expiring within one hour"
    );
    Ok(Some(grant))
}

fn client(reference: &Reference) -> Result<Client> {
    let http = reqwest::Client::builder()
        .user_agent(concat!("ever-one/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(90))
        .build()?;
    Ok(Client::new(http, reference.registry())
        .with_check(UrlCheck::new(|_| Err("registry origin only".into()))))
}

pub(super) struct Fetched {
    pub bytes: Vec<u8>,
    pub signature: String,
    pub records: Option<Vec<u8>>,
    pub summary: Option<Value>,
}

impl Pull {
    pub(super) async fn fetch(
        &self,
        source: &Source,
        pem: &str,
        pin: Option<&str>,
    ) -> Result<Fetched> {
        let reference = reference(
            self.registry.as_deref().context("missing registry")?,
            pin.context("missing package digest")?,
        )?;
        let selector = self.signature_digest.as_deref().map(sha256).transpose()?;
        ever_one_app_release::publisher_digest(pem)?;
        let grant = grant(self.registry_grant_file.as_deref(), &reference, false)?;
        let client = client(&reference)?;
        let mut session = client
            .session(grant.as_ref())
            .map_err(|_| anyhow::anyhow!("registry grant expired"))?;
        Stored {
            reference: &reference,
            source,
            pem,
        }
        .pull(&mut session, selector.as_ref())
        .await
    }
}

impl Access {
    pub(super) async fn publish(
        &self,
        source: &Source,
        bytes: &[u8],
        pem: &str,
        mut report: Value,
        yes: bool,
    ) -> Result<Value> {
        let parts = detached::split(source, bytes, pem)?;
        let reference = reference(
            self.registry.as_deref().context("missing registry")?,
            report["package"]
                .as_str()
                .context("missing package digest")?,
        )?;
        let records = self
            .records_file
            .as_deref()
            .map(|path| read_file(path, records::LIMIT))
            .transpose()?;
        if let Some(body) = &records {
            report["records"] = records::check(source, bytes, pem, body)?;
        }
        let manifest = transport::signature(&parts, records.as_deref());
        let pin = Digest::sha256_of(&manifest);
        report["registry"] = json!(reference.name());
        report["signatureDigest"] = json!(pin.to_string());
        if !yes {
            report["status"] = json!("planned");
            report["next"] = json!(
                "Review the registry, package and signature. Repeat with --yes to publish by digest. Registries without native discovery use the OCI referrers index tag."
            );
            return Ok(report);
        }
        let grant = grant(self.registry_grant_file.as_deref(), &reference, true)?;
        let client = client(&reference)?;
        let mut session = client
            .session(grant.as_ref())
            .map_err(|_| anyhow::anyhow!("registry grant expired"))?;
        let stored = Stored {
            reference: &reference,
            source,
            pem,
        };
        stored
            .publish(&mut session, &parts, &manifest, records.as_deref())
            .await?;
        drop(parts);
        let fetched = stored.pull(&mut session, Some(&pin)).await?;
        ensure!(
            bytes == fetched.bytes && records == fetched.records,
            "registry publication did not reproduce the original attachment"
        );
        report["status"] = json!("published");
        Ok(report)
    }
}
