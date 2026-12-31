//! Shared OCI read path for author tools and deployment recovery.
//! The caller selects the registry, repository, pins and trusted publisher.
//! A registry never supplies the verification key.
use super::{
    Source,
    detached::{MEDIA_TYPE, Parts, STATEMENT_LIMIT, Signature},
    records,
};
use anyhow::{Context as _, Result, ensure};
use ever_one_image_registry_api::{
    Artifact, Blob, Descriptor, Digest, PinnedReader, Reference, artifact::MANIFEST_MEDIA_TYPE,
};
use serde_json::Value;
mod workspace;
use std::collections::{BTreeMap, BTreeSet};
pub use workspace::WorkspaceRelease;

/// Reconstructed, verified distribution. Applying it still requires the
/// checks of [`crate::verify`] and independent deployment authorization.
pub struct Fetched {
    /// Canonical signed release attachment.
    pub bytes: Vec<u8>,
    /// Manifest digest of the selected signature.
    pub signature: String,
    /// Optional signed records attachment.
    pub records: Option<Vec<u8>>,
    /// Verified summary when supplied.
    pub summary: Option<Value>,
}

/// Parse a canonical lower-case SHA-256 pin.
///
/// # Errors
/// Invalid or noncanonical digest.
pub fn sha256(raw: &str) -> Result<Digest> {
    let d = raw
        .parse::<Digest>()
        .map_err(|_| anyhow::anyhow!("expected a sha256 digest"))?;
    ensure!(
        d.algorithm() == "sha256" && d.to_string() == raw,
        "expected a canonical sha256 digest"
    );
    Ok(d)
}

fn subject(digest: &Digest, size: usize) -> Descriptor {
    Descriptor {
        media_type: MANIFEST_MEDIA_TYPE.into(),
        digest: digest.clone(),
        size: size as u64,
    }
}

fn artifact(descriptor: &Descriptor, statement: &[u8], records: Option<&[u8]>) -> Vec<u8> {
    let layers = std::iter::once((MEDIA_TYPE, statement))
        .chain(records.map(|b| (records::MEDIA_TYPE, b)))
        .map(|(kind, data)| Blob {
            media_type: kind.into(),
            data: data.to_vec(),
            annotations: BTreeMap::new(),
        })
        .collect();
    Artifact {
        artifact_type: MEDIA_TYPE.into(),
        subject: Some(descriptor.digest.clone()),
        layers,
        annotations: BTreeMap::new(),
    }
    .manifest(Some(descriptor))
}

/// The signature referrer's exact manifest bytes, including any signed records.
#[must_use]
pub fn signature(parts: &Parts, records: Option<&[u8]>) -> Vec<u8> {
    artifact(
        &subject(&Digest::sha256_of(&parts.manifest), parts.manifest.len()),
        &parts.statement,
        records,
    )
}

async fn statement(
    session: &mut dyn PinnedReader,
    package: &Reference,
    descriptor: &Descriptor,
    id: &str,
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let m = session
        .pinned_manifest(&package.pinned(sha256(id)?))
        .await
        .map_err(|_| anyhow::anyhow!("could not read the App signature manifest"))?;
    ensure!(
        m.len() <= 8192 && Digest::sha256_of(&m) == sha256(id)?,
        "unexpected App signature manifest"
    );
    let doc: Value =
        serde_json::from_slice(&m).map_err(|_| anyhow::anyhow!("invalid registry manifest"))?;
    let layer = &doc["layers"][0];
    let digest = sha256(
        layer["digest"]
            .as_str()
            .context("missing signature layer")?,
    )?;
    ensure!(
        layer["size"]
            .as_u64()
            .is_some_and(|n| n > 0 && n <= STATEMENT_LIMIT as u64),
        "invalid signature size"
    );
    let bytes = session
        .pinned_blob(&package.pinned(digest), STATEMENT_LIMIT)
        .await
        .map_err(|_| anyhow::anyhow!("could not read the App signature"))?;
    let records = if let Some(layer) = doc["layers"].get(1) {
        ensure!(
            layer["mediaType"] == records::MEDIA_TYPE
                && layer["size"]
                    .as_u64()
                    .is_some_and(|n| n > 0 && n <= records::LIMIT as u64),
            "invalid packing records layer"
        );
        let digest = sha256(layer["digest"].as_str().context("missing records digest")?)?;
        Some(
            session
                .pinned_blob(&package.pinned(digest), records::LIMIT)
                .await
                .map_err(|_| anyhow::anyhow!("could not read packing records"))?,
        )
    } else {
        None
    };
    ensure!(
        m == artifact(descriptor, &bytes, records.as_deref()),
        "signature manifest or subject mismatch"
    );
    Ok((bytes, records))
}

/// Fetch the package and exactly one matching, trusted signature. The
/// author CLI supplies its discovered set. Recovery always supplies a single pin.
///
/// # Errors
/// Missing, ambiguous, damaged or unverifiable data.
pub async fn pull(
    session: &mut dyn PinnedReader,
    reference: &Reference,
    source: &Source,
    pem: &str,
    signatures: &BTreeSet<String>,
) -> Result<Fetched> {
    ensure!(
        reference.tag().is_none() && (1..=16).contains(&signatures.len()),
        "expected one pinned package and its signatures"
    );
    let package = reference.digest().context("missing package pin")?;
    ensure!(
        package.algorithm() == "sha256",
        "expected a SHA-256 package pin"
    );
    let m = session
        .pinned_manifest(reference)
        .await
        .map_err(|_| anyhow::anyhow!("could not read the pinned package manifest"))?;
    ensure!(
        m.len() <= 8192 && Digest::sha256_of(&m) == *package,
        "unexpected S6 manifest"
    );
    let descriptor = subject(package, m.len());
    let mut selected = None;
    for id in signatures {
        let (bytes, records) = statement(session, reference, &descriptor, id).await?;
        if let Ok(sig) = Signature::check(source, &package.to_string(), &bytes, pem) {
            ensure!(
                selected.is_none(),
                "several signatures match, select --signature-digest"
            );
            selected = Some((sig, id.clone(), records));
        }
    }
    let (sig, id, records) = selected
        .context("no registry signature matched this package, repository, tag and publisher")?;
    let mut blobs = BTreeMap::new();
    for (digest, size) in sig.required(&m)? {
        let data = session
            .pinned_blob(&reference.pinned(sha256(&digest)?), size)
            .await
            .map_err(|_| anyhow::anyhow!("a registry package layer is missing or damaged"))?;
        ensure!(data.len() == size, "incorrect package layer length");
        blobs.insert(digest, data);
    }
    let bytes = sig.attach(&m, &blobs)?;
    let summary = records
        .as_deref()
        .map(|body| records::check(source, &bytes, pem, body))
        .transpose()?;
    Ok(Fetched {
        bytes,
        signature: id,
        records,
        summary,
    })
}
