//! [`Pusher`]: a [`Distribution`] the conformance scenarios can push test images into, over the
//! distribution API (A-H11-3): a container registry under test takes the same uploads a builder
//! makes.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_image_registry_api::artifact::{Blob, MANIFEST_MEDIA_TYPE};
use ever_one_image_registry_api::conformance::{ScriptedRegistry, TestImage};
use ever_one_image_registry_api::{
    Artifact, Digest, ImageRegistry, Platform, RegistryError, RegistryGrant,
};
use serde_json::{Value, json};

use crate::client::Session;
use crate::registry::Distribution;

/// The media type of an OCI image index.
const INDEX_MEDIA_TYPE: &str = "application/vnd.oci.image.index.v1+json";
/// The media type of an OCI image configuration.
const CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.image.config.v1+json";
/// The media type of an uncompressed layer.
const LAYER_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar";

/// A registry under test, with uploads.
#[derive(Debug, Clone)]
pub struct Pusher {
    registry: Arc<Distribution>,
}

impl Pusher {
    /// Pushes into `registry`.
    #[must_use]
    pub fn new(registry: Arc<Distribution>) -> Self {
        Self { registry }
    }

    /// One platform's image: its configuration and layer, then its manifest (by digest). Answers
    /// the manifest's descriptor fields: digest and size.
    async fn platform_image(
        session: &mut Session<'_>,
        repository: &str,
        platform: &Platform,
        salt: &str,
        tag: Option<&str>,
    ) -> Result<(Digest, usize), RegistryError> {
        let layer = format!("layer {salt} {platform}").into_bytes();
        let layer_digest = session.push_blob(repository, &layer).await?;
        let mut config = json!({
            "architecture": platform.architecture(),
            "os": platform.os(),
            "config": { "Labels": { "salt": salt } },
            "rootfs": { "type": "layers", "diff_ids": [layer_digest.to_string()] },
        });
        if let Some(variant) = platform.variant() {
            config["variant"] = json!(variant);
        }
        let config = serde_json::to_vec(&config).unwrap_or_default();
        let config_digest = session.push_blob(repository, &config).await?;
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_MEDIA_TYPE,
            "config": {
                "mediaType": CONFIG_MEDIA_TYPE,
                "digest": config_digest.to_string(),
                "size": config.len(),
            },
            "layers": [{
                "mediaType": LAYER_MEDIA_TYPE,
                "digest": layer_digest.to_string(),
                "size": layer.len(),
            }],
        }))
        .unwrap_or_default();
        let digest = Digest::sha256_of(&manifest);
        let reference = tag.map_or_else(|| digest.to_string(), str::to_owned);
        session
            .put_manifest(repository, &reference, MANIFEST_MEDIA_TYPE, &manifest)
            .await?;
        Ok((digest, manifest.len()))
    }
}

#[async_trait]
impl ScriptedRegistry for Pusher {
    fn registry(&self) -> Arc<dyn ImageRegistry> {
        self.registry.clone()
    }

    async fn push_image(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        tag: &str,
        image: &TestImage,
    ) -> Result<Digest, RegistryError> {
        let mut session = self.registry.client().session(Some(grant))?;
        if let [platform] = image.platforms.as_slice() {
            let (digest, _) =
                Self::platform_image(&mut session, repository, platform, &image.salt, Some(tag))
                    .await?;
            return Ok(digest);
        }
        let mut manifests: Vec<Value> = Vec::new();
        for platform in &image.platforms {
            let (digest, size) =
                Self::platform_image(&mut session, repository, platform, &image.salt, None).await?;
            let mut entry = json!({
                "mediaType": MANIFEST_MEDIA_TYPE,
                "digest": digest.to_string(),
                "size": size,
                "platform": { "os": platform.os(), "architecture": platform.architecture() },
            });
            if let Some(variant) = platform.variant() {
                entry["platform"]["variant"] = json!(variant);
            }
            manifests.push(entry);
        }
        let index = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": INDEX_MEDIA_TYPE,
            "manifests": manifests,
        }))
        .unwrap_or_default();
        session
            .put_manifest(repository, tag, INDEX_MEDIA_TYPE, &index)
            .await
    }

    async fn push_referrer(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        subject: &Digest,
        artifact_type: &str,
    ) -> Result<Digest, RegistryError> {
        let artifact = Artifact {
            artifact_type: artifact_type.to_owned(),
            subject: Some(subject.clone()),
            layers: vec![Blob {
                media_type: artifact_type.to_owned(),
                data: format!("referrer of {subject}").into_bytes(),
                annotations: std::collections::BTreeMap::new(),
            }],
            annotations: std::collections::BTreeMap::new(),
        };
        self.registry
            .push_artifact(grant, repository, &artifact, None)
            .await
    }
}
