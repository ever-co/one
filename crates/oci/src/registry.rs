//! [`Distribution`]: an [`ImageRegistry`] over the distribution API. What differs between
//! registries is how a grant is minted ([`Grants`]: a token signed by One for the built-in
//! registry, a provider's credential elsewhere) and what they can do ([`Capabilities`]).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_image_registry_api::artifact::{
    Blob, Descriptor, EMPTY_MEDIA_TYPE, MANIFEST_MEDIA_TYPE,
};
use ever_one_image_registry_api::reference::check_tag;
use ever_one_image_registry_api::{
    Artifact, Capabilities, CopySource, Digest, ImageRegistry, MAX_GRANT_TTL, Platform, Reference,
    Referrer, RegistryError, RegistryGrant, RepoScope, Resolved, TagPage, TagQuery,
};
use serde_json::Value;

use crate::client::{Client, MANIFEST_MAX, Manifest, Session, UrlCheck};

/// The largest image configuration read (to learn a single image's platform).
const CONFIG_MAX: usize = 4 * 1024 * 1024;

/// The largest artifact layer read back (a signature's payload is a few hundred bytes).
const LAYER_MAX: usize = 4 * 1024 * 1024;

/// The most layers an artifact read back may have.
const LAYERS_MAX: usize = 64;

/// The annotation `BuildKit` marks an attestation manifest of an index with.
const REFERENCE_TYPE: &str = "vnd.docker.reference.type";

/// How a registry's grants are minted.
#[async_trait]
pub trait Grants: Send + Sync {
    /// A grant for `scopes`, living at most `ttl` (already capped at [`MAX_GRANT_TTL`]).
    ///
    /// # Errors
    /// Whatever stops the minting (a credential refused, a provider unreachable).
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError>;
}

/// A registry spoken to over the distribution API.
#[derive(Clone)]
pub struct Distribution {
    client: Client,
    upstream: Option<(reqwest::Client, UrlCheck)>,
    capabilities: Capabilities,
    ca_bundle: Option<String>,
    grants: Arc<dyn Grants>,
}

impl std::fmt::Debug for Distribution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Distribution")
            .field("endpoint", &self.client.endpoint())
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

impl Distribution {
    /// The registry `client` speaks to, which can do what `capabilities` says, whose grants
    /// `grants` mints; `ca_bundle` is the authority to trust for it (handed to builders and nodes).
    #[must_use]
    pub fn new(
        client: Client,
        capabilities: Capabilities,
        ca_bundle: Option<String>,
        grants: Arc<dyn Grants>,
    ) -> Self {
        Self {
            client,
            upstream: None,
            capabilities,
            ca_bundle,
            grants,
        }
    }

    /// Reads other registries (a copy's source) with `http` instead of this registry's client (whose
    /// outbound policy may admit only this registry), fetching what they hand over elsewhere (their
    /// token services, their blobs' redirects) only where `check` admits.
    #[must_use]
    pub fn with_upstream(mut self, http: reqwest::Client, check: UrlCheck) -> Self {
        self.upstream = Some((http, check));
        self
    }

    /// The client.
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The client for `registry`: this one, or another over the upstream HTTP client (else this
    /// registry's).
    fn client_for(&self, registry: &str) -> Client {
        if registry == self.client.endpoint() {
            return self.client.clone();
        }
        let (http, check) = match &self.upstream {
            Some((http, check)) => (http, Some(check)),
            None => (self.client.http(), self.client.check()),
        };
        let client = Client::new(http.clone(), registry);
        match check {
            Some(check) => client.with_check(check.clone()),
            None => client,
        }
    }

    /// The descriptor of `digest` in `repository` (an artifact's subject).
    async fn descriptor(
        session: &mut Session<'_>,
        repository: &str,
        digest: &Digest,
    ) -> Result<Descriptor, RegistryError> {
        let m = session.manifest(repository, &digest.to_string()).await?;
        Ok(Descriptor {
            media_type: m.media_type,
            digest: m.digest,
            size: u64::try_from(m.bytes.len()).unwrap_or(u64::MAX),
        })
    }

    /// The platforms an image holds: its index's entries, or its configuration's for a single
    /// image (none for an artifact).
    async fn platforms(
        session: &mut Session<'_>,
        repository: &str,
        manifest: &Manifest,
    ) -> Result<Vec<Platform>, RegistryError> {
        let json = manifest.json()?;
        if manifest.is_index() {
            return Ok(index_platforms(&json));
        }
        let Some(config) = json.get("config") else {
            return Ok(Vec::new());
        };
        let media_type = config
            .get("mediaType")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if media_type == EMPTY_MEDIA_TYPE || json.get("artifactType").is_some() {
            return Ok(Vec::new());
        }
        let Some(digest) = config
            .get("digest")
            .and_then(Value::as_str)
            .and_then(|d| d.parse::<Digest>().ok())
        else {
            return Ok(Vec::new());
        };
        let bytes = session.blob(repository, &digest, CONFIG_MAX).await?;
        let config: Value = serde_json::from_slice(&bytes)
            .map_err(|e| RegistryError::Failed(format!("the configuration {digest}: {e}")))?;
        Ok(platform_of(&config).into_iter().collect())
    }

    /// Copies the manifest `digest` (and what it names) from `from_repository` into
    /// `repository`, children first.
    async fn copy_manifest(
        from: &mut Session<'_>,
        to: &mut Session<'_>,
        from_repository: &str,
        repository: &str,
        digest: &Digest,
    ) -> Result<Manifest, RegistryError> {
        let manifest = from.manifest(from_repository, &digest.to_string()).await?;
        let json = manifest.json()?;
        if manifest.is_index() {
            for child in descriptors(json.get("manifests")) {
                let copied = Box::pin(Self::copy_manifest(
                    from,
                    to,
                    from_repository,
                    repository,
                    &child,
                ))
                .await?;
                to.put_manifest(
                    repository,
                    &child.to_string(),
                    &copied.media_type,
                    &copied.bytes,
                )
                .await?;
            }
        } else {
            let config = json
                .get("config")
                .map(std::slice::from_ref)
                .unwrap_or_default();
            let layers = json
                .get("layers")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for blob in config.iter().chain(layers) {
                if let Some(d) = blob
                    .get("digest")
                    .and_then(Value::as_str)
                    .and_then(|d| d.parse::<Digest>().ok())
                {
                    to.copy_blob(from, from_repository, repository, &d).await?;
                }
            }
        }
        Ok(manifest)
    }
}

/// The digests an index's `manifests` name.
fn descriptors(list: Option<&Value>) -> Vec<Digest> {
    list.and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.get("digest").and_then(Value::as_str))
                .filter_map(|d| d.parse::<Digest>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The platforms of an index's images (attestation manifests left out).
fn index_platforms(index: &Value) -> Vec<Platform> {
    let Some(entries) = index.get("manifests").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter(|e| {
            e.get("annotations")
                .and_then(|a| a.get(REFERENCE_TYPE))
                .is_none()
        })
        .filter_map(|e| e.get("platform"))
        .filter_map(platform_of)
        .collect()
}

/// `{os, architecture, variant}` as a platform (`unknown/unknown` is none).
fn platform_of(v: &Value) -> Option<Platform> {
    let os = v.get("os").and_then(Value::as_str)?;
    let architecture = v.get("architecture").and_then(Value::as_str)?;
    if os == "unknown" || architecture == "unknown" {
        return None;
    }
    let text = match v.get("variant").and_then(Value::as_str) {
        Some(variant) if !variant.is_empty() => format!("{os}/{architecture}/{variant}"),
        _ => format!("{os}/{architecture}"),
    };
    text.parse().ok()
}

/// A manifest's annotations (string values only).
fn annotations(v: Option<&Value>) -> BTreeMap<String, String> {
    v.and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// What a reference names in its repository: its digest, else its tag.
fn reference_of(reference: &Reference) -> Result<String, RegistryError> {
    reference
        .digest()
        .map(ToString::to_string)
        .or_else(|| reference.tag().map(str::to_owned))
        .ok_or_else(|| RegistryError::Invalid(format!("{reference:?} names no tag or digest")))
}

#[async_trait]
impl ImageRegistry for Distribution {
    fn endpoint(&self) -> &str {
        self.client.endpoint()
    }

    fn pinned_reader<'a>(
        &'a self,
        grant: &'a RegistryGrant,
    ) -> Result<Box<dyn ever_one_image_registry_api::PinnedReader + 'a>, RegistryError> {
        if grant.registry != self.endpoint() {
            return Err(RegistryError::Denied("wrong registry".into()));
        }
        Ok(Box::new(self.client.session(Some(grant))?))
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    fn ca_bundle(&self) -> Option<String> {
        self.ca_bundle.clone()
    }

    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        self.grants.grant(scopes, ttl.min(MAX_GRANT_TTL)).await
    }

    async fn resolve(
        &self,
        grant: &RegistryGrant,
        reference: &Reference,
    ) -> Result<Resolved, RegistryError> {
        let what = reference_of(reference)?;
        let mut session = self.client.session(Some(grant))?;
        let manifest = session.manifest(reference.repository(), &what).await?;
        let platforms = Self::platforms(&mut session, reference.repository(), &manifest).await?;
        Ok(Resolved {
            digest: manifest.digest,
            media_type: manifest.media_type,
            platforms,
        })
    }

    async fn tags(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        query: &TagQuery,
    ) -> Result<TagPage, RegistryError> {
        if !self.capabilities.tag_listing {
            return Err(RegistryError::Unsupported("tag listing".into()));
        }
        let limit = query.limit.max(1);
        let mut session = self.client.session(Some(grant))?;
        let page = session
            .tags(repository, limit.saturating_add(1), query.after.as_deref())
            .await?;
        let more = page.more || page.tags.len() > limit;
        let tags: Vec<String> = page.tags.into_iter().take(limit).collect();
        let next = if more { tags.last().cloned() } else { None };
        Ok(TagPage { tags, next })
    }

    async fn delete(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<(), RegistryError> {
        if !self.capabilities.delete {
            return Err(RegistryError::Unsupported("delete".into()));
        }
        let mut session = self.client.session(Some(grant))?;
        session.delete_manifest(repository, digest).await
    }

    async fn referrers(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<Vec<Referrer>, RegistryError> {
        if !self.capabilities.referrers {
            return Err(RegistryError::Unsupported("referrers".into()));
        }
        let mut session = self.client.session(Some(grant))?;
        let Some(index) = session.referrers(repository, digest).await? else {
            return Err(RegistryError::Unsupported(
                "referrers: the registry has no referrers API".into(),
            ));
        };
        Ok(index
            .get("manifests")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| {
                        let digest = e.get("digest")?.as_str()?.parse::<Digest>().ok()?;
                        let artifact_type = e
                            .get("artifactType")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        Some(Referrer {
                            digest,
                            artifact_type,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn push_artifact(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        artifact: &Artifact,
        tag: Option<&str>,
    ) -> Result<Digest, RegistryError> {
        if let Some(tag) = tag {
            check_tag(tag)?;
        }
        let mut session = self.client.session(Some(grant))?;
        let subject = match &artifact.subject {
            Some(digest) => Some(Self::descriptor(&mut session, repository, digest).await?),
            None => None,
        };
        session.push_blob(repository, b"{}").await?;
        for layer in &artifact.layers {
            session.push_blob(repository, &layer.data).await?;
        }
        let bytes = artifact.manifest(subject.as_ref());
        let digest = Digest::sha256_of(&bytes);
        session
            .put_manifest(repository, &digest.to_string(), MANIFEST_MEDIA_TYPE, &bytes)
            .await?;
        if let Some(tag) = tag {
            session
                .put_manifest(repository, tag, MANIFEST_MEDIA_TYPE, &bytes)
                .await?;
        }
        Ok(digest)
    }

    async fn fetch_artifact(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<Artifact, RegistryError> {
        let mut session = self.client.session(Some(grant))?;
        let manifest = session.manifest(repository, &digest.to_string()).await?;
        let json = manifest.json()?;
        let config_type = json
            .get("config")
            .and_then(|c| c.get("mediaType"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let artifact_type = match json.get("artifactType").and_then(Value::as_str) {
            Some(t) => t.to_owned(),
            None if config_type == EMPTY_MEDIA_TYPE => String::new(),
            None => {
                return Err(RegistryError::NotFound(format!(
                    "{repository}@{digest} is an image, not an artifact"
                )));
            }
        };
        let entries = json
            .get("layers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if entries.len() > LAYERS_MAX {
            return Err(RegistryError::Failed(format!(
                "{repository}@{digest} has more than {LAYERS_MAX} layers"
            )));
        }
        let mut layers = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(layer) = entry
                .get("digest")
                .and_then(Value::as_str)
                .and_then(|d| d.parse::<Digest>().ok())
            else {
                return Err(RegistryError::Failed(format!(
                    "{repository}@{digest}: a layer without a digest"
                )));
            };
            let data = session.blob(repository, &layer, LAYER_MAX).await?;
            layers.push(Blob {
                media_type: entry
                    .get("mediaType")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                data,
                annotations: annotations(entry.get("annotations")),
            });
        }
        Ok(Artifact {
            artifact_type,
            subject: json
                .get("subject")
                .and_then(|s| s.get("digest"))
                .and_then(Value::as_str)
                .and_then(|d| d.parse().ok()),
            layers,
            annotations: annotations(json.get("annotations")),
        })
    }

    async fn copy(
        &self,
        source: &CopySource,
        grant: &RegistryGrant,
        repository: &str,
        tags: &[String],
    ) -> Result<Digest, RegistryError> {
        let Some(digest) = source.reference.digest() else {
            return Err(RegistryError::Invalid(
                "a copy's source is pinned by digest".into(),
            ));
        };
        for tag in tags {
            check_tag(tag)?;
        }
        let from_client = self.client_for(source.reference.registry());
        let mut from = from_client.session(source.grant.as_ref())?;
        let mut to = self.client.session(Some(grant))?;
        let from_repository = source.reference.repository();
        let manifest =
            Self::copy_manifest(&mut from, &mut to, from_repository, repository, digest).await?;
        if manifest.bytes.len() > MANIFEST_MAX {
            return Err(RegistryError::Failed(format!(
                "{from_repository}@{digest} is larger than {MANIFEST_MAX} bytes"
            )));
        }
        to.put_manifest(
            repository,
            &digest.to_string(),
            &manifest.media_type,
            &manifest.bytes,
        )
        .await?;
        for tag in tags {
            to.put_manifest(repository, tag, &manifest.media_type, &manifest.bytes)
                .await?;
        }
        Ok(manifest.digest)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{annotations, index_platforms, platform_of};

    #[test]
    fn an_index_names_its_images_platforms_and_not_its_attestations() {
        let index = json!({
            "manifests": [
                { "digest": "sha256:a", "platform": { "os": "linux", "architecture": "amd64" } },
                { "digest": "sha256:b", "platform": { "os": "linux", "architecture": "arm64", "variant": "v8" } },
                { "digest": "sha256:c", "platform": { "os": "unknown", "architecture": "unknown" } },
                {
                    "digest": "sha256:d",
                    "platform": { "os": "linux", "architecture": "amd64" },
                    "annotations": { "vnd.docker.reference.type": "attestation-manifest" }
                }
            ]
        });
        let got: Vec<String> = index_platforms(&index)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(got, ["linux/amd64", "linux/arm64/v8"]);
        assert!(platform_of(&json!({ "os": "linux" })).is_none());
        let a = annotations(Some(&json!({ "a": "1", "b": 2 })));
        assert_eq!(a.len(), 1);
        assert_eq!(a["a"], "1");
    }
}
