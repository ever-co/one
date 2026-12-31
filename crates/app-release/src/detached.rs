//! A registry keeps the S6 manifest and its parts intact. Only the signed
//! release identity travels alongside it. No keys are obtained from storage.
use super::{
    BTreeMap, Blob, DECODED_LIMIT, Deserialize, Envelope, Result, STANDARD, Serialize, Source,
    authenticate, ensure, hash, inspect, read_manifest,
};
use base64::Engine as _;

/// The OCI artifact type and layer media type for the small signed statement.
pub const MEDIA_TYPE: &str = "application/vnd.ever.app.release.v1+json";
/// Upper bound before reading or decoding a signature from a registry.
pub const STATEMENT_LIMIT: usize = 4096;

/// Verified bytes for publication. This does not authorize an install.
pub struct Parts {
    /// Original S6 manifest.
    pub manifest: Vec<u8>,
    /// Config and layers keyed by digest.
    pub blobs: BTreeMap<String, Vec<u8>>,
    /// Detached repository, tag, digest, optional image and signature.
    pub statement: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Statement {
    schema: u8,
    repository: String,
    tag: String,
    digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    signature: String,
}

/// Authenticate a release produced by the packer, refusing to change the
/// attachment digest when reconstructing it from registry storage.
///
/// # Errors
/// Invalid or noncanonical attachment.
pub fn split(source: &Source, bytes: &[u8], pem: &str) -> Result<Parts> {
    let (release, _) = authenticate(source, source.tag(), bytes, pem)?;
    let envelope: Envelope = serde_json::from_slice(bytes)?;
    let statement = serde_json::to_vec(&Statement {
        schema: envelope.schema,
        repository: envelope.repository,
        tag: envelope.tag,
        digest: envelope.digest,
        image: envelope.image,
        signature: envelope.signature,
    })?;
    let parts = Parts {
        manifest: release.manifest,
        blobs: release.blobs,
        statement,
    };
    let checked = Signature::check(source, &hash(&parts.manifest), &parts.statement, pem)?;
    ensure!(
        checked.encode(&parts.manifest, &parts.blobs)? == bytes,
        "publish the original attachment from app pack without reformatting"
    );
    Ok(parts)
}

/// A signature tied to a known source and package. Its contents cannot be
/// used as a deployment decision. Verify the reassembled release as usual.
pub struct Signature<'a> {
    source: &'a Source,
    pem: &'a str,
    envelope: Envelope,
}

impl<'a> Signature<'a> {
    /// Check the publisher and exact destination before downloading package layers.
    ///
    /// # Errors
    /// Malformed, unsigned, untrusted or unrelated statement.
    pub fn check(source: &'a Source, digest: &str, bytes: &[u8], pem: &'a str) -> Result<Self> {
        ensure!(
            bytes.len() <= STATEMENT_LIMIT,
            "oversized release signature"
        );
        let s: Statement = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("invalid release signature"))?;
        ensure!(
            s.digest == digest && serde_json::to_vec(&s)? == bytes,
            "unexpected release signature"
        );
        let envelope = Envelope {
            schema: s.schema,
            repository: s.repository,
            tag: s.tag,
            digest: s.digest,
            image: s.image,
            signature: s.signature,
            manifest: String::new(),
            blobs: Vec::new(),
        };
        super::check_signature(source, source.tag(), &envelope, pem)?;
        Ok(Self {
            source,
            pem,
            envelope,
        })
    }

    /// Check manifest identity, order, digests and the aggregate size
    /// before requesting any blobs.
    ///
    /// # Errors
    /// The manifest does not describe one bounded S6 package.
    pub fn required(&self, manifest: &[u8]) -> Result<BTreeMap<String, usize>> {
        let parts = read_manifest(&self.envelope.digest, manifest)
            .map_err(|_| anyhow::anyhow!("invalid package manifest or digest"))?;
        let mut sizes = BTreeMap::new();
        let mut remaining = DECODED_LIMIT.checked_sub(manifest.len());
        for part in parts {
            remaining = remaining.and_then(|n| n.checked_sub(part.size));
            ensure!(remaining.is_some(), "package exceeds 64 MiB");
            ensure!(
                sizes
                    .insert(part.digest, part.size)
                    .is_none_or(|old| old == part.size),
                "inconsistent package sizes"
            );
        }
        Ok(sizes)
    }

    fn encode(mut self, manifest: &[u8], blobs: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
        self.envelope.manifest = STANDARD.encode(manifest);
        self.envelope.blobs = blobs
            .iter()
            .map(|(digest, data)| Blob {
                digest: digest.clone(),
                bytes: STANDARD.encode(data),
            })
            .collect();
        Ok(serde_json::to_vec(&self.envelope)?)
    }

    /// Recreate the exact attachment, including sorted blobs, and fully check it.
    ///
    /// # Errors
    /// Missing, changed, oversized or unexpected content.
    pub fn attach(self, manifest: &[u8], blobs: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
        let required = self.required(manifest)?;
        ensure!(
            required.len() == blobs.len()
                && blobs
                    .iter()
                    .all(|(k, data)| required.get(k) == Some(&data.len())),
            "unexpected package parts"
        );
        let (source, pem) = (self.source, self.pem);
        let bytes = self.encode(manifest, blobs)?;
        inspect(source, source.tag(), &bytes, pem)?;
        Ok(bytes)
    }
}
