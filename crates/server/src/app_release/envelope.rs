//! A release is transport for one immutable, content-addressed S6 package.
//! The signature binds the repository and tag as well as the content and registry.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, ensure};
use axum::body::Bytes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ever_app_package::{PackageConfig, PackageForm, WrittenPackage, read_manifest, read_package};
use ever_one_crypto::ecdsa;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    LIMIT,
    github::{Source, valid_tag},
};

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

impl Envelope {
    fn message(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "ever-one-app-release",
            self.schema,
            &self.repository,
            &self.tag,
            &self.digest,
            &self.image,
        ))?)
    }
}

pub(crate) fn seal(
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
    verify(&source, Some(tag), &bytes, &ecdsa::public_pem_of(key)?)?;
    Ok(bytes)
}

pub(super) struct Verified {
    pub config: PackageConfig,
    pub document: Vec<u8>,
    pub spec: Value,
    pub assets: BTreeMap<String, Bytes>,
    pub image: Option<String>,
    pub digest: String,
    pub tag: String,
    pub publisher: String,
}

impl Verified {
    /// Carry the authenticated document and immutable files through to both static paths.
    pub(super) fn snapshot(self) -> crate::app_dev::Snapshot {
        let runtime = &self.spec["runtime"];
        let selected = if runtime["form"] == "static" {
            runtime
        } else {
            runtime
                .get("alternatives")
                .and_then(Value::as_array)
                .and_then(|list| list.iter().find(|r| r["form"] == "static"))
                .unwrap_or(runtime)
        };
        let config = &selected["static"];
        crate::app_dev::Snapshot {
            document: self.document,
            public_access: self.spec["access"]["default"] == "public",
            standard_output: config["dir"] == "public",
            name: self.config.name,
            files: self.assets,
            index: config["notFound"] == "index",
        }
    }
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

pub(super) fn verify(
    source: &Source,
    tag: Option<&str>,
    bytes: &[u8],
    pem: &str,
) -> Result<Verified> {
    ensure!(bytes.len() <= LIMIT, "oversized release");
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid release envelope"))?;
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
        content.migrations.is_empty()
            && content.tools.is_none()
            && config.marks.as_ref().is_none_or(Vec::is_empty),
        "this installer cannot apply migrations, tools or build substitutions"
    );
    let spec = validate_document(&config, content.spec)?;
    let assets = content
        .assets
        .into_iter()
        .map(|f| (f.path.into_owned(), Bytes::copy_from_slice(f.bytes)))
        .collect();
    Ok(Verified {
        config,
        document: content.spec.to_vec(),
        spec,
        assets,
        image: env.image,
        digest: env.digest,
        tag: env.tag,
        publisher,
    })
}
