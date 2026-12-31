//! A release is transport for one immutable, content-addressed S6 package.
//! The signature binds the repository and tag as well as the content and registry.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use ever_app_package::{PackageConfig, PackageForm, WrittenPackage, read_manifest, read_package};
use ever_one_crypto::ecdsa;
use ever_one_edge_cloud_api::{Package, ProviderError, UploadPlan};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

pub mod detached;
pub mod private;
pub mod records;
pub mod registry;
mod review;
pub mod stages;
pub use review::{LocalReview, review_documents, review_local};
pub mod tools;
mod upgrade;
pub use upgrade::inspect_upgrade;

#[cfg(test)]
mod tests;

/// Maximum signed attachment size, in bytes.
pub const LIMIT: usize = 96 * 1024 * 1024;

const PREFIX: &str = "https://github.com/";

/// A parsed public repository with an optional release tag.
#[derive(Debug, PartialEq, Eq)]
pub struct Source {
    slug: String,
    tag: Option<String>,
}

/// Whether a tag is safe as a single path segment.
#[must_use]
pub fn valid_tag(tag: &str) -> bool {
    (1..=128).contains(&tag.len())
        && tag
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
        && !tag.contains("..")
        && !tag.ends_with('.')
}

impl Source {
    /// Parse a public GitHub repository or an exact release URL.
    ///
    /// # Errors
    /// Returns an error on unsupported hosts, credentials or ambiguous paths.
    pub fn parse(raw: &str) -> Result<Self> {
        // Parse the original spelling, before a URL parser can fold '..' or backslashes.
        let error = "use https://github.com/OWNER/REPO or a /releases/tag/VERSION link";
        let path = raw.strip_prefix(PREFIX).context(error)?;
        let mut segments = path.strip_suffix('/').unwrap_or(path).split('/');
        let owner = segments.next().context(error)?;
        let repo = segments.next().context(error)?;
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        ensure!(
            (1..=39).contains(&owner.len())
                && !owner.starts_with('-')
                && !owner.ends_with('-')
                && owner
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && (1..=100).contains(&repo.len())
                && !repo.ends_with('.')
                && !repo
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("git"))
                && repo
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            error
        );
        let tag = match segments.next() {
            None => None,
            Some("releases") if segments.next() == Some("tag") => {
                let tag = segments.next().context(error)?;
                ensure!(valid_tag(tag) && segments.next().is_none(), error);
                Some(tag.to_owned())
            }
            _ => bail!(error),
        };
        Ok(Self {
            slug: format!("{owner}/{repo}").to_ascii_lowercase(),
            tag,
        })
    }

    /// Lowercase owner and repository, separated by a slash.
    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// Exact tag, if present in the URL.
    #[must_use]
    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    /// Canonical repository URL with no tag.
    #[must_use]
    pub fn repository(&self) -> String {
        format!("{PREFIX}{}", self.slug)
    }
}

const DECODED_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    schema: u8,
    repository: String,
    tag: String,
    digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    manifest: String,
    blobs: Vec<Blob>,
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Blob {
    digest: String,
    bytes: String,
}

fn signed_message(
    schema: u8,
    repository: &str,
    tag: &str,
    digest: &str,
    image: Option<&str>,
) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "ever-one-app-release",
        schema,
        repository,
        tag,
        digest,
        image,
    ))?)
}

impl Envelope {
    fn message(&self) -> Result<Vec<u8>> {
        signed_message(
            self.schema,
            &self.repository,
            &self.tag,
            &self.digest,
            self.image.as_deref(),
        )
    }
}

/// Sign the package identity, source and optional immutable image reference.
///
/// # Errors
/// Returns an error on invalid inputs or if the resulting release fails verification.
pub fn seal(
    package: &WrittenPackage,
    repository: &str,
    tag: &str,
    image: Option<&str>,
    key: &[u8],
) -> Result<Vec<u8>> {
    let source = Source::parse(repository)?;
    ensure!(
        source.tag.is_none() && valid_tag(tag),
        "give a repository URL and a release version tag"
    );
    ensure!(
        package.manifest.len() + package.blobs.values().map(Vec::len).sum::<usize>()
            <= DECODED_LIMIT,
        "packages may contain at most 64 MiB in this format"
    );
    let mut envelope = Envelope {
        schema: 1,
        repository: source.repository(),
        tag: tag.to_owned(),
        digest: package.head.digest.clone(),
        image: image.map(str::to_owned),
        manifest: STANDARD.encode(&package.manifest),
        blobs: package
            .blobs
            .iter()
            .map(|(digest, bytes)| Blob {
                digest: digest.clone(),
                bytes: STANDARD.encode(bytes),
            })
            .collect(),
        signature: String::new(),
    };
    envelope.signature = STANDARD.encode(ecdsa::sign_p256(key, &envelope.message()?)?);
    let bytes = serde_json::to_vec(&envelope)?;
    // Authoring and installation must agree, including S1/S6 cross-checks.
    inspect(&source, Some(tag), &bytes, &ecdsa::public_pem_of(key)?)?;
    Ok(bytes)
}

/// Authenticated content for a consumer. Use [Authenticated] for target-side decisions.
pub struct Details {
    /// Package metadata.
    pub config: PackageConfig,
    /// Original App document bytes.
    pub document: Vec<u8>,
    /// Validated version 2 spec.
    pub spec: Value,
    /// Static assets indexed by package path.
    pub assets: BTreeMap<String, Bytes>,
    /// Prebuilt worker modules from the authenticated package.
    pub worker: BTreeMap<String, Bytes>,
    /// Fully qualified digest-pinned image when applicable.
    pub image: Option<String>,
    /// S6 manifest digest.
    pub digest: String,
    /// Signed release tag.
    pub tag: String,
    /// Short signing-key identifier for presentation only.
    pub publisher: String,
}

/// A verified attachment bound to the exact key, source and S6 bytes.
/// Construct only with [verify]. A host must independently authorize the key
/// for this repository and check any rights requested by the document.
pub struct Authenticated {
    details: Details,
    repository: String,
    envelope: String,
    signature: Bytes,
    publisher: String,
    document: String,
    manifest: Vec<u8>,
    blobs: BTreeMap<String, Vec<u8>>,
}

impl Authenticated {
    /// Recheck the retained signed release against the entire approved identity.
    /// The publisher key must come from the workspace's current trust policy.
    ///
    /// # Errors
    /// Rejects any change in attachment, publisher, document or package.
    pub fn edge_package(&self, plan: &UploadPlan) -> Result<Package<'_>, ProviderError> {
        if plan.release != self.envelope_digest()
            || plan.publisher != self.publisher_digest()
            || plan.document != self.document_digest()
            || plan.package != self.details().digest
        {
            return Err(ProviderError::Conflict("verified release changed"));
        }
        Ok(Package {
            manifest: self.manifest(),
            blobs: self.blobs(),
        })
    }

    /// Borrow the inspected document and artifact metadata.
    #[must_use]
    pub fn details(&self) -> &Details {
        &self.details
    }

    /// Drop the retained S6 bytes once local verification is complete.
    #[must_use]
    pub fn into_details(self) -> Details {
        self.details
    }

    /// Canonical URL covered by the signature.
    #[must_use]
    pub fn repository(&self) -> &str {
        &self.repository
    }

    /// SHA-256 of the entire attachment including its signature.
    #[must_use]
    pub fn envelope_digest(&self) -> &str {
        &self.envelope
    }

    /// Full SHA-256 of the trusted publisher's DER public key.
    #[must_use]
    pub fn publisher_digest(&self) -> &str {
        &self.publisher
    }

    /// SHA-256 of the exact source document.
    #[must_use]
    pub fn document_digest(&self) -> &str {
        &self.document
    }

    /// Signed S6 manifest, without reserialization.
    #[must_use]
    pub fn manifest(&self) -> &[u8] {
        &self.manifest
    }

    /// Complete original S6 content addressed by digest.
    #[must_use]
    pub fn blobs(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.blobs
    }
}

/// Full SHA-256 of the publisher's DER public key, with the digest prefix.
/// Used by the CLI and the workspace signer registry before signature checks.
///
/// # Errors
/// A malformed public key or an unsupported key type.
pub fn publisher_digest(pem: &str) -> Result<String> {
    ecdsa::kid_of(pem).context("invalid publisher key")?;
    let (label, der) = ever_one_crypto::pem_to_der(pem)?;
    ensure!(label == "PUBLIC KEY", "invalid publisher public key");
    Ok(hash(&der))
}

fn hash(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn valid_image(image: &str, digest: &str) -> bool {
    let Some((name, hash)) = image.split_once('@') else {
        return false;
    };
    let Some((registry, path)) = name.split_once('/') else {
        return false;
    };
    hash == digest
        && image.len() <= 512
        && registry.contains('.')
        && registry.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
        && path.split('/').all(|part| {
            part.as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                && part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_.".contains(&c))
        })
}

fn validate_document(config: &PackageConfig, bytes: &[u8]) -> Result<Value> {
    let reading = ever_one_app_document::read_bytes(bytes);
    ensure!(
        reading.version == Some(2) && reading.is_clean() && reading.document.is_some(),
        "invalid version 2 App document"
    );
    let doc = reading.value.context("missing App document")?;
    ensure!(
        doc["kind"] == "app" && doc["name"] == config.name,
        "App identity does not match package"
    );
    let runtime = &doc["spec"]["runtime"];
    let primary = runtime["form"].as_str().unwrap_or("container");
    ensure!(
        primary == config.form.name()
            || runtime["alternatives"]
                .as_array()
                .is_some_and(|forms| forms.iter().any(|alt| alt["form"] == config.form.name())),
        "package form is absent from the App document"
    );
    Ok(doc["spec"].clone())
}

type PackageParts = (Vec<u8>, BTreeMap<String, Vec<u8>>);

fn unpack(env: &Envelope) -> Result<PackageParts> {
    let manifest = STANDARD
        .decode(&env.manifest)
        .context("invalid package manifest encoding")?;
    let parts = read_manifest(&env.digest, &manifest)
        .map_err(|_| anyhow::anyhow!("invalid package manifest or digest"))?;
    let mut expected: BTreeSet<_> = parts.iter().map(|p| p.digest.as_str()).collect();
    ensure!(
        expected.len() == env.blobs.len(),
        "unexpected number of package parts"
    );
    let mut total = manifest.len();
    let mut blobs = BTreeMap::new();
    for blob in &env.blobs {
        ensure!(
            expected.remove(blob.digest.as_str()),
            "duplicate or unknown package part"
        );
        let data = STANDARD
            .decode(&blob.bytes)
            .context("invalid package part encoding")?;
        total += data.len();
        ensure!(total <= DECODED_LIMIT, "package exceeds 64 MiB");
        blobs.insert(blob.digest.clone(), data);
    }
    Ok((manifest, blobs))
}

/// Verify the signed attachment against a separately trusted public key.
/// The optional tag may be resolved by a release host. Any tag in the source
/// must independently agree. This operation does no I/O.
///
/// # Errors
/// Rejects invalid signatures, mismatched identities or malformed or unsupported content.
pub fn verify(
    source: &Source,
    tag: Option<&str>,
    bytes: &[u8],
    pem: &str,
) -> Result<Authenticated> {
    let (verified, tools) = authenticate(source, tag, bytes, pem)?;
    supported(verified, &tools)
}

fn supported(verified: Authenticated, tools: &[Value]) -> Result<Authenticated> {
    ensure!(
        tools.is_empty(),
        "the selected installer cannot grant App tools"
    );
    ensure!(
        verified.details.config.migrations.is_none(),
        "the selected installer cannot apply database migrations"
    );
    Ok(verified)
}

/// A compact inline release must fit the normal JSON action body limit after
/// quoting. Larger distributions keep using the offline and registry paths.
pub const INLINE_LIMIT: usize = 1024 * 1024;

/// Authenticate the complete attachment and return only the immutable identity
/// needed to compare a CLI download with an independent workspace check.
/// This conveys no authority to deploy or run the package.
///
/// # Errors
/// A bad signature, unsafe package, or disagreement with the source or tag.
pub fn checked_identity(source: &Source, tag: &str, bytes: &[u8], pem: &str) -> Result<Value> {
    let (release, _) = authenticate(source, Some(tag), bytes, pem)?;
    let app = release.details();
    Ok(serde_json::json!({
        "repository":release.repository(), "tag":app.tag,
        "package":app.digest, "attachment":release.envelope_digest(),
        "document":release.document_digest(), "publisher":release.publisher_digest(),
        "name":app.config.name, "version":app.config.version,
        "form":app.config.form.name(), "commit":app.config.commit,
    }))
}

/// Publisher metadata only. Deliberately carries neither an executable package
/// nor a capability that a deployment adapter can accept.
pub struct Inspection {
    /// Signed S6 metadata including the ordered migration hashes.
    pub config: PackageConfig,
    /// Digest of the package manifest.
    pub digest: String,
    /// Exact release tag.
    pub tag: String,
    /// Pinned container reference, when present.
    pub image: Option<String>,
    /// Number of static files verified.
    pub assets: usize,
    /// Independently reconstructed names, effects and hashes. No approval or dispatch rights.
    pub tools: Vec<Value>,
}

/// Inspect a signed distribution without granting permission to run it.
///
/// # Errors
/// Returns an error if the source, signature, document and archive do not agree.
pub fn inspect(source: &Source, tag: Option<&str>, bytes: &[u8], pem: &str) -> Result<Inspection> {
    let (verified, tools) = authenticate(source, tag, bytes, pem)?;
    Ok(inspection(verified, tools))
}

fn inspection(verified: Authenticated, tools: Vec<Value>) -> Inspection {
    let app = verified.into_details();
    Inspection {
        config: app.config,
        digest: app.digest,
        tag: app.tag,
        image: app.image,
        assets: app.assets.len(),
        tools,
    }
}

fn check_migrations(config: &PackageConfig, spec: &Value) -> Result<()> {
    let mut declared = BTreeSet::new();
    for need in spec["needs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| n.get("migrations").is_some())
    {
        ensure!(
            config.form == PackageForm::Worker
                && need["type"] == "sql"
                && need["migrations"]
                    .as_object()
                    .is_some_and(|o| o.len() == 1 && o.contains_key("dir"))
                && need["engines"]
                    .as_array()
                    .is_some_and(|engines| engines.iter().any(|e| e == "sqlite" || e == "any")),
            "only SQLite worker migration files can be distributed"
        );
        declared.insert(need["name"].as_str().context("missing SQL need name")?);
    }
    let mut provided = BTreeSet::new();
    for step in config.migrations.iter().flat_map(|m| &m.files) {
        let (name, file) = step.path.split_once('/').context("missing SQL binding")?;
        ensure!(
            std::path::Path::new(file)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
                && !file.contains('/')
                && step.phase == ever_app_package::MigrationPhase::Expand,
            "only additive migration files can be distributed"
        );
        provided.insert(name);
    }
    ensure!(
        provided == declared,
        "database declarations and migration files differ"
    );
    Ok(())
}

fn check_signature(
    source: &Source,
    tag: Option<&str>,
    env: &Envelope,
    pem: &str,
) -> Result<(String, Vec<u8>)> {
    ensure!(
        env.schema == 1 && env.repository == source.repository(),
        "unsupported schema or repository mismatch"
    );
    ensure!(
        valid_tag(&env.tag)
            && tag.is_none_or(|t| t == env.tag)
            && source.tag.as_ref().is_none_or(|t| t == &env.tag),
        "release tag mismatch"
    );
    let publisher = ecdsa::kid_of(pem).context("invalid publisher key")?;
    let signature = STANDARD
        .decode(&env.signature)
        .context("invalid signature encoding")?;
    ensure!(
        ecdsa::verify_p256(pem, &env.message()?, &signature),
        "release signature does not match the trusted publisher"
    );
    Ok((publisher, signature))
}

fn authenticate(
    source: &Source,
    tag: Option<&str>,
    bytes: &[u8],
    pem: &str,
) -> Result<(Authenticated, Vec<Value>)> {
    ensure!(bytes.len() <= LIMIT, "oversized release");
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid release envelope"))?;
    let (publisher, signature) = check_signature(source, tag, &env, pem)?;
    let (manifest, blobs) = unpack(&env)?;
    let content = read_package(&env.digest, &manifest, &blobs)
        .map_err(|_| anyhow::anyhow!("package content failed verification"))?;
    let config = content.head.config;
    ensure!(
        config.commit.is_some()
            && (env.tag == config.version || env.tag == format!("v{}", config.version)),
        "package needs a commit and a matching version tag"
    );
    ensure!(
        match (&env.image, &config.image) {
            (Some(image), Some(digest)) =>
                config.form == PackageForm::Container && valid_image(image, digest),
            (None, None) => config.form != PackageForm::Container,
            _ => false,
        },
        "expected an image by digest on a fully qualified registry matching the package"
    );
    ensure!(
        config.marks.as_ref().is_none_or(Vec::is_empty),
        "this installer cannot apply build substitutions"
    );
    let spec = validate_document(&config, content.spec)?;
    check_migrations(&config, &spec)?;
    let tools = tools::check(&config.name, &spec, content.tools.as_ref())?;
    let worker = content
        .worker
        .into_iter()
        .map(|f| (f.path.into_owned(), Bytes::copy_from_slice(f.bytes)))
        .collect();
    let assets = content
        .assets
        .into_iter()
        .map(|f| (f.path.into_owned(), Bytes::copy_from_slice(f.bytes)))
        .collect();
    let signer = publisher_digest(pem)?;
    let document = hash(content.spec);
    let details = Details {
        config,
        document: content.spec.to_vec(),
        spec,
        assets,
        worker,
        image: env.image,
        digest: env.digest,
        tag: env.tag,
        publisher,
    };
    Ok((
        Authenticated {
            details,
            repository: env.repository,
            envelope: hash(bytes),
            signature: Bytes::from(signature),
            publisher: signer,
            document,
            manifest,
            blobs,
        },
        tools,
    ))
}
