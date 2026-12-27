//! Artifacts beside an image (decision 31): a signature is an OCI manifest whose layers are small
//! blobs, stored as a referrer of the image it signs or, where a registry has no referrers API,
//! under a tag derived from the image's digest.
//!
//! [`signature`] is the cosign-compatible "simple signing" format: the signed payload names the
//! image's digest, and the signature (base64 ASN.1 DER, ECDSA P-256 over SHA-256) is an annotation
//! of the payload's layer, so the published public key verifies it with the usual tools.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::Digest;

/// The media type of an OCI image manifest.
pub const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
/// The OCI empty descriptor's media type (an artifact's config).
pub const EMPTY_MEDIA_TYPE: &str = "application/vnd.oci.empty.v1+json";

/// What a manifest points at: its media type, digest and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    /// Its media type.
    pub media_type: String,
    /// Its digest.
    pub digest: Digest,
    /// Its size in bytes.
    pub size: u64,
}

/// One layer of an artifact: its bytes, what they are, and its annotations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    /// Its media type.
    pub media_type: String,
    /// The bytes.
    pub data: Vec<u8>,
    /// Its annotations.
    pub annotations: BTreeMap<String, String>,
}

/// An artifact stored in a registry as an OCI image manifest with an empty config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// What it is (the manifest's `artifactType`).
    pub artifact_type: String,
    /// The image it refers to, if any.
    pub subject: Option<Digest>,
    /// Its layers.
    pub layers: Vec<Blob>,
    /// The manifest's annotations.
    pub annotations: BTreeMap<String, String>,
}

impl Artifact {
    /// The manifest that stores it (JSON bytes): an empty config, a descriptor per layer, and
    /// `subject` (the referred image's descriptor) when given. A provider pushes these bytes, and
    /// their SHA-256 is the artifact's digest.
    #[must_use]
    pub fn manifest(&self, subject: Option<&Descriptor>) -> Vec<u8> {
        let layers: Vec<Value> = self
            .layers
            .iter()
            .map(|blob| {
                let mut layer = json!({
                    "mediaType": blob.media_type,
                    "digest": Digest::sha256_of(&blob.data).to_string(),
                    "size": blob.data.len(),
                });
                if !blob.annotations.is_empty() {
                    layer["annotations"] = json!(blob.annotations);
                }
                layer
            })
            .collect();
        let mut manifest = Map::new();
        manifest.insert("schemaVersion".into(), json!(2));
        manifest.insert("mediaType".into(), json!(MANIFEST_MEDIA_TYPE));
        manifest.insert("artifactType".into(), json!(self.artifact_type));
        manifest.insert(
            "config".into(),
            json!({
                "mediaType": EMPTY_MEDIA_TYPE,
                "digest": Digest::sha256_of(b"{}").to_string(),
                "size": 2,
                "data": "e30=",
            }),
        );
        manifest.insert("layers".into(), Value::Array(layers));
        if let Some(subject) = subject {
            manifest.insert(
                "subject".into(),
                json!({
                    "mediaType": subject.media_type,
                    "digest": subject.digest.to_string(),
                    "size": subject.size,
                }),
            );
        }
        if !self.annotations.is_empty() {
            manifest.insert("annotations".into(), json!(self.annotations));
        }
        serde_json::to_vec(&Value::Object(manifest)).unwrap_or_default()
    }
}

/// The cosign-compatible simple-signing format (decision 31).
pub mod signature {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::{Artifact, Blob};
    use crate::Digest;

    /// The artifact type of a signature stored as a referrer.
    pub const ARTIFACT_TYPE: &str = "application/vnd.dev.cosign.artifact.sig.v1+json";
    /// The media type of a signed payload.
    pub const PAYLOAD_MEDIA_TYPE: &str = "application/vnd.dev.cosign.simplesigning.v1+json";
    /// The layer annotation holding the base64 signature.
    pub const SIGNATURE_ANNOTATION: &str = "dev.cosignproject.cosign/signature";
    /// The payload's `critical.type`.
    pub const PAYLOAD_TYPE: &str = "cosign container image signature";
    /// The largest payload read back (a payload is a few hundred bytes).
    pub const PAYLOAD_MAX: usize = 16 * 1024;

    /// The payload that signs `digest` of `repository` (`host/path`).
    #[must_use]
    pub fn payload(repository: &str, digest: &Digest) -> Vec<u8> {
        let value = json!({
            "critical": {
                "identity": { "docker-reference": repository },
                "image": { "docker-manifest-digest": digest.to_string() },
                "type": PAYLOAD_TYPE,
            },
            "optional": null,
        });
        serde_json::to_vec(&value).unwrap_or_default()
    }

    /// The digest a payload signs, if it is a simple-signing payload.
    #[must_use]
    pub fn signed_digest(payload: &[u8]) -> Option<String> {
        if payload.len() > PAYLOAD_MAX {
            return None;
        }
        let value: Value = serde_json::from_slice(payload).ok()?;
        let critical = value.get("critical")?;
        (critical.get("type")?.as_str()? == PAYLOAD_TYPE).then_some(())?;
        critical
            .get("image")?
            .get("docker-manifest-digest")?
            .as_str()
            .map(str::to_owned)
    }

    /// The tag a signature is stored under where the registry has no referrers API:
    /// `sha256-<hex>.sig`.
    #[must_use]
    pub fn tag(digest: &Digest) -> String {
        format!("{}-{}.sig", digest.algorithm(), digest.hex())
    }

    /// A payload's layer with its base64 signature.
    #[must_use]
    pub fn layer(payload: Vec<u8>, signature_base64: &str) -> Blob {
        Blob {
            media_type: PAYLOAD_MEDIA_TYPE.into(),
            data: payload,
            annotations: BTreeMap::from([(
                SIGNATURE_ANNOTATION.to_owned(),
                signature_base64.to_owned(),
            )]),
        }
    }

    /// The signature artifact of `subject`: one layer per signature.
    #[must_use]
    pub fn artifact(subject: &Digest, layers: Vec<Blob>) -> Artifact {
        Artifact {
            artifact_type: ARTIFACT_TYPE.into(),
            subject: Some(subject.clone()),
            layers,
            annotations: BTreeMap::new(),
        }
    }

    /// The `(payload, base64 signature)` of each signature layer of an artifact.
    #[must_use]
    pub fn signatures(artifact: &Artifact) -> Vec<(&[u8], &str)> {
        artifact
            .layers
            .iter()
            .filter(|l| l.media_type == PAYLOAD_MEDIA_TYPE)
            .filter_map(|l| {
                l.annotations
                    .get(SIGNATURE_ANNOTATION)
                    .map(|s| (l.data.as_slice(), s.as_str()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_artifact_names_its_digest_and_has_a_stable_manifest() {
        let digest = Digest::sha256_of(b"image");
        let payload = signature::payload("registry.test/ws/web", &digest);
        assert_eq!(signature::signed_digest(&payload), Some(digest.to_string()));
        assert_eq!(signature::signed_digest(b"{\"critical\":{}}"), None);
        assert_eq!(
            signature::tag(&digest),
            format!("sha256-{}.sig", digest.hex())
        );
        let artifact = signature::artifact(&digest, vec![signature::layer(payload, "c2ln")]);
        assert_eq!(signature::signatures(&artifact).len(), 1);
        let subject = Descriptor {
            media_type: MANIFEST_MEDIA_TYPE.into(),
            digest: digest.clone(),
            size: 10,
        };
        let manifest: Value = serde_json::from_slice(&artifact.manifest(Some(&subject))).unwrap();
        assert_eq!(manifest["artifactType"], signature::ARTIFACT_TYPE);
        assert_eq!(manifest["subject"]["digest"], digest.to_string());
        assert_eq!(
            manifest["layers"][0]["annotations"][signature::SIGNATURE_ANNOTATION],
            "c2ln"
        );
        assert_eq!(artifact.manifest(None), artifact.manifest(None));
    }
}
