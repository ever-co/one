//! OCI 1.1 publication by digest. No version tags, registry-supplied keys
//! or secondary hosts. A publication is complete only after discovery and
//! byte-for-byte reconstruction through the normal download path.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, ensure};
use ever_one_app_release::detached::{MEDIA_TYPE, Parts, STATEMENT_LIMIT, Signature};
use ever_one_app_release::records;
use ever_one_image_registry_api::{
    Artifact, Blob, Descriptor, Digest, Reference, artifact::MANIFEST_MEDIA_TYPE,
};
use ever_one_oci::Session;
use serde_json::Value;

use super::{Source, sha256};

pub(super) struct Stored<'a> {
    pub reference: &'a Reference,
    pub source: &'a Source,
    pub pem: &'a str,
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

pub(super) fn signature(parts: &Parts, records: Option<&[u8]>) -> Vec<u8> {
    artifact(
        &subject(&Digest::sha256_of(&parts.manifest), parts.manifest.len()),
        &parts.statement,
        records,
    )
}

fn candidates(index: &Value, pin: Option<&Digest>) -> Result<BTreeSet<String>> {
    ensure!(
        index["schemaVersion"] == 2,
        "invalid registry referrer index"
    );
    let entries = index["manifests"]
        .as_array()
        .context("missing referrer list")?;
    let mut ids = BTreeSet::new();
    for entry in entries.iter().filter(|e| e["artifactType"] == MEDIA_TYPE) {
        let Some(id) = entry["digest"].as_str() else {
            continue;
        };
        if pin.is_some_and(|p| p.to_string() != id) {
            continue;
        }
        ensure!(
            entry["mediaType"] == MANIFEST_MEDIA_TYPE
                && entry["size"]
                    .as_u64()
                    .is_some_and(|n| (1..=8192).contains(&n)),
            "invalid signature descriptor"
        );
        ids.insert(sha256(id)?.to_string());
        ensure!(
            ids.len() <= 16,
            "too many App signatures, select --signature-digest"
        );
    }
    Ok(ids)
}

async fn listed(
    session: &mut Session<'_>,
    repo: &str,
    digest: &Digest,
    pin: Option<&Digest>,
) -> Result<BTreeSet<String>> {
    let index = session
        .referrer_index(repo, digest)
        .await
        .map_err(|_| anyhow::anyhow!("could not read the complete registry referrers index"))?;
    candidates(&index, pin)
}

async fn statement(
    session: &mut Session<'_>,
    repo: &str,
    descriptor: &Descriptor,
    id: &str,
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let m = session
        .manifest(repo, id)
        .await
        .map_err(|_| anyhow::anyhow!("could not read the App signature manifest"))?;
    ensure!(
        m.bytes.len() <= 8192 && m.media_type == MANIFEST_MEDIA_TYPE,
        "unexpected App signature manifest"
    );
    let doc = m
        .json()
        .map_err(|_| anyhow::anyhow!("invalid registry manifest"))?;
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
        .blob(repo, &digest, STATEMENT_LIMIT)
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
                .blob(repo, &digest, records::LIMIT)
                .await
                .map_err(|_| anyhow::anyhow!("could not read packing records"))?,
        )
    } else {
        None
    };
    ensure!(
        m.bytes == artifact(descriptor, &bytes, records.as_deref()),
        "signature manifest or subject mismatch"
    );
    Ok((bytes, records))
}

impl Stored<'_> {
    pub(super) async fn publish(
        &self,
        session: &mut Session<'_>,
        parts: &Parts,
        signed: &[u8],
        records: Option<&[u8]>,
    ) -> Result<()> {
        let repo = self.reference.repository();
        let package = self.reference.digest().context("missing package pin")?;
        ensure!(
            *package == Digest::sha256_of(&parts.manifest),
            "package pin mismatch"
        );
        for (digest, bytes) in &parts.blobs {
            let stored = session
                .push_blob(repo, bytes)
                .await
                .map_err(|_| anyhow::anyhow!("registry refused a package blob"))?;
            ensure!(
                stored.to_string() == *digest,
                "unexpected package blob digest"
            );
        }
        session
            .put_manifest(
                repo,
                &package.to_string(),
                MANIFEST_MEDIA_TYPE,
                &parts.manifest,
            )
            .await
            .map_err(|_| anyhow::anyhow!("registry refused the S6 package manifest"))?;
        let pin = Digest::sha256_of(signed);
        if !listed(session, repo, package, Some(&pin))
            .await?
            .contains(&pin.to_string())
        {
            for blob in [b"{}".as_slice(), parts.statement.as_slice()]
                .into_iter()
                .chain(records)
            {
                session
                    .push_blob(repo, blob)
                    .await
                    .map_err(|_| anyhow::anyhow!("registry refused a signature blob"))?;
            }
            session
                .put_referrer(repo, package, signed)
                .await
                .map_err(|_| {
                    anyhow::anyhow!("registry did not confirm the App signature subject")
                })?;
        }
        Ok(())
    }

    pub(super) async fn pull(
        &self,
        session: &mut Session<'_>,
        pin: Option<&Digest>,
    ) -> Result<super::Fetched> {
        let repo = self.reference.repository();
        let package = self.reference.digest().context("missing package pin")?;
        let m = session
            .manifest(repo, &package.to_string())
            .await
            .map_err(|_| anyhow::anyhow!("could not read the pinned package manifest"))?;
        ensure!(
            m.media_type == MANIFEST_MEDIA_TYPE && m.bytes.len() <= 8192,
            "unexpected S6 manifest"
        );
        let descriptor = subject(package, m.bytes.len());
        let mut selected = None;
        for id in listed(session, repo, package, pin).await? {
            let (bytes, records) = statement(session, repo, &descriptor, &id).await?;
            if let Ok(sig) = Signature::check(self.source, &package.to_string(), &bytes, self.pem) {
                ensure!(
                    selected.is_none(),
                    "several signatures match, select --signature-digest"
                );
                selected = Some((sig, id, records));
            }
        }
        let (sig, id, records) = selected
            .context("no registry signature matched this package, repository, tag and publisher")?;
        let mut blobs = BTreeMap::new();
        for (digest, size) in sig.required(&m.bytes)? {
            let data = session
                .blob(repo, &sha256(&digest)?, size)
                .await
                .map_err(|_| anyhow::anyhow!("a registry package layer is missing or damaged"))?;
            ensure!(data.len() == size, "incorrect package layer length");
            blobs.insert(digest, data);
        }
        let bytes = sig.attach(&m.bytes, &blobs)?;
        let summary = records
            .as_deref()
            .map(|body| records::check(self.source, &bytes, self.pem, body))
            .transpose()?;
        Ok(super::Fetched {
            bytes,
            signature: id,
            records,
            summary,
        })
    }
}
