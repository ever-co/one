//! OCI 1.1 publication by digest. No version tags, registry-supplied keys
//! or secondary hosts. A publication is complete only after discovery and
//! byte-for-byte reconstruction through the normal download path.
use std::collections::BTreeSet;

use super::{Source, sha256};
use anyhow::{Context as _, Result, ensure};
use ever_one_app_release::detached::{MEDIA_TYPE, Parts};
use ever_one_image_registry_api::{Digest, Reference, artifact::MANIFEST_MEDIA_TYPE};
use ever_one_oci::Session;
use serde_json::Value;

pub(super) struct Stored<'a> {
    pub reference: &'a Reference,
    pub source: &'a Source,
    pub pem: &'a str,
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
        let package = self.reference.digest().context("missing package pin")?;
        let ids = listed(session, self.reference.repository(), package, pin).await?;
        ever_one_app_release::registry::pull(session, self.reference, self.source, self.pem, &ids)
            .await
    }
}
