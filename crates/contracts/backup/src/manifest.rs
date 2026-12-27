//! The manifest beside each backup object (decision 17): what the object holds and how to check
//! it, signed Ed25519 with the installation's backup signing key, so a destination describes
//! itself. A restore needs only the bucket and an identity, and "attach existing bucket" rebuilds a
//! catalogue from the signed manifests; a tampered manifest fails its signature (A-H15-14).

use base64::Engine as _;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

/// What the source was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSource {
    /// `database`, `volume`, `stack-process` or `instance`.
    pub kind: String,
    /// The subject's id.
    pub id: String,
    /// Its name when the backup was taken.
    pub name: String,
    /// The engine (`postgres`), or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub engine: String,
    /// The engine's version, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The method (`pg_dump`).
    pub method: String,
}

/// A backup object's manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    /// The archive format (`tar+zstd+age/v1`).
    pub format: String,
    /// `bk_…`.
    pub backup_id: String,
    /// The workspace (`None`: One's own instance backup).
    pub workspace: Option<String>,
    /// What was backed up.
    pub source: ManifestSource,
    /// The object's key at the destination.
    pub object_key: String,
    /// When the backup was taken (Unix seconds).
    pub created_at: i64,
    /// Plaintext bytes (the tar's entries).
    pub bytes_plain: u64,
    /// Ciphertext bytes (the object's size).
    pub bytes_cipher: u64,
    /// Entries in the tar.
    pub file_count: u64,
    /// SHA-256 of the tar.
    pub sha256_tar: String,
    /// SHA-256 of the object.
    pub sha256_cipher: String,
    /// The fingerprints of the recipients it is encrypted to.
    pub recipients: Vec<String>,
}

/// A manifest and its signature. The manifest is kept as the JSON text that was signed, so a
/// reader verifies those exact bytes and then reads the fields it knows: a manifest from a newer
/// writer, with fields this version does not have, still verifies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedManifest {
    /// The manifest's JSON, exactly as signed.
    pub manifest: String,
    /// The signing key's id: the first 16 hex digits of the SHA-256 of its public key.
    pub key_id: String,
    /// Ed25519 over the bytes of `manifest`, base64.
    pub signature: String,
}

/// Why a manifest is not trusted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// The signing key does not parse (PKCS#8 Ed25519 expected).
    #[error("the signing key is not an Ed25519 PKCS#8 key")]
    Key,
    /// Signed by another key.
    #[error("signed by key {0}, not by this installation's")]
    OtherKey(String),
    /// The signature does not match the manifest.
    #[error("the manifest's signature does not match it")]
    Signature,
    /// The document is not a signed manifest.
    #[error("not a signed manifest: {0}")]
    Malformed(String),
}

/// The id of an Ed25519 public key.
#[must_use]
pub fn key_id(public_key: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, public_key);
    hex::encode(&digest.as_ref()[..8])
}

/// A new signing key, PKCS#8 (what `ONE_BACKUP_SIGNING_KEY` holds, base64).
///
/// # Errors
/// The system's random source failing.
pub fn generate_signing_key() -> Result<Vec<u8>, ManifestError> {
    Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .map(|k| k.as_ref().to_vec())
        .map_err(|_| ManifestError::Key)
}

/// The public key of a PKCS#8 signing key.
///
/// # Errors
/// [`ManifestError::Key`].
pub fn public_key(pkcs8: &[u8]) -> Result<Vec<u8>, ManifestError> {
    Ed25519KeyPair::from_pkcs8(pkcs8)
        .map(|k| k.public_key().as_ref().to_vec())
        .map_err(|_| ManifestError::Key)
}

impl SignedManifest {
    /// Signs `manifest` with the PKCS#8 Ed25519 key `pkcs8`.
    ///
    /// # Errors
    /// [`ManifestError::Key`].
    pub fn sign(manifest: &BackupManifest, pkcs8: &[u8]) -> Result<Self, ManifestError> {
        let json =
            serde_json::to_string(manifest).map_err(|e| ManifestError::Malformed(e.to_string()))?;
        Self::sign_text(json, pkcs8)
    }

    /// Signs manifest JSON as it is.
    pub(crate) fn sign_text(json: String, pkcs8: &[u8]) -> Result<Self, ManifestError> {
        let key = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|_| ManifestError::Key)?;
        let signature = key.sign(json.as_bytes());
        Ok(Self {
            key_id: key_id(key.public_key().as_ref()),
            signature: base64::engine::general_purpose::STANDARD.encode(signature.as_ref()),
            manifest: json,
        })
    }

    /// The manifest, when it is signed by `public_key`.
    ///
    /// # Errors
    /// Another key's signature, one that does not match, or signed text that is not a manifest.
    pub fn verify(&self, public_key: &[u8]) -> Result<BackupManifest, ManifestError> {
        let expected = key_id(public_key);
        if self.key_id != expected {
            return Err(ManifestError::OtherKey(self.key_id.clone()));
        }
        let signature = base64::engine::general_purpose::STANDARD
            .decode(&self.signature)
            .map_err(|_| ManifestError::Signature)?;
        UnparsedPublicKey::new(&ED25519, public_key)
            .verify(self.manifest.as_bytes(), &signature)
            .map_err(|_| ManifestError::Signature)?;
        serde_json::from_str(&self.manifest).map_err(|e| ManifestError::Malformed(e.to_string()))
    }

    /// The document written beside the object.
    ///
    /// # Errors
    /// [`ManifestError::Malformed`] (it serializes).
    pub fn to_json(&self) -> Result<Vec<u8>, ManifestError> {
        serde_json::to_vec_pretty(self).map_err(|e| ManifestError::Malformed(e.to_string()))
    }

    /// Reads a document written beside an object (its signature still to verify).
    ///
    /// # Errors
    /// [`ManifestError::Malformed`].
    pub fn from_json(bytes: &[u8]) -> Result<Self, ManifestError> {
        serde_json::from_slice(bytes).map_err(|e| ManifestError::Malformed(e.to_string()))
    }
}
