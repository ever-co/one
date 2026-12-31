//! OCI 1.1 subject discovery, including the referrers tag schema for
//! registries without the API. Only the derived index tag may change.
//! Writers must serialize updates where a registry ignores HTTP preconditions.
use super::{Digest, HeaderMap, HeaderValue, MANIFEST_MAX, RegistryError, Session, Value, header};
use ever_one_image_registry_api::artifact::MANIFEST_MEDIA_TYPE;
use serde_json::json;

const INDEX: &str = "application/vnd.oci.image.index.v1+json";

fn invalid() -> RegistryError {
    RegistryError::Invalid("unexpected OCI referrers index or subject".into())
}

fn tag(subject: &Digest) -> Result<String, RegistryError> {
    if subject.algorithm() != "sha256" {
        return Err(invalid());
    }
    Ok(format!("sha256-{}", subject.hex()))
}

fn descriptor(subject: &Digest, bytes: &[u8]) -> Result<Value, RegistryError> {
    let doc: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if doc["schemaVersion"] != 2
        || doc["mediaType"] != MANIFEST_MEDIA_TYPE
        || doc["subject"]["digest"] != subject.to_string()
    {
        return Err(invalid());
    }
    let kind = doc["artifactType"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| doc["config"]["mediaType"].as_str())
        .ok_or_else(invalid)?;
    let mut entry = json!({"mediaType":MANIFEST_MEDIA_TYPE,"digest":Digest::sha256_of(bytes).to_string(),"size":bytes.len(),"artifactType":kind});
    if let Some(annotations) = doc.get("annotations") {
        if !annotations.is_object() {
            return Err(invalid());
        }
        entry["annotations"] = annotations.clone();
    }
    Ok(entry)
}

struct Tagged {
    index: Value,
    prior: Option<Digest>,
}

impl Tagged {
    fn absent() -> Self {
        Self {
            index: json!({"schemaVersion":2,"mediaType":INDEX,"manifests":[]}),
            prior: None,
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, RegistryError> {
        let index: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if index["schemaVersion"] != 2
            || index["mediaType"] != INDEX
            || index.get("subject").is_some()
            || index.get("artifactType").is_some()
        {
            return Err(invalid());
        }
        for item in index["manifests"].as_array().ok_or_else(invalid)? {
            if item.get("platform").is_some()
                || item["mediaType"] != MANIFEST_MEDIA_TYPE
                || item["artifactType"].as_str().is_none_or(str::is_empty)
                || !item["size"].is_u64()
                || item["digest"]
                    .as_str()
                    .and_then(|d| d.parse::<Digest>().ok())
                    .is_none()
            {
                return Err(invalid());
            }
        }
        Ok(Self {
            index,
            prior: Some(Digest::sha256_of(bytes)),
        })
    }

    fn append(&mut self, entry: Value) -> Result<bool, RegistryError> {
        let list = self.index["manifests"].as_array_mut().ok_or_else(invalid)?;
        if let Some(existing) = list.iter().find(|value| value["digest"] == entry["digest"]) {
            return if existing == &entry {
                Ok(false)
            } else {
                Err(invalid())
            };
        }
        list.push(entry);
        Ok(true)
    }

    fn precondition(&self) -> Result<HeaderMap, RegistryError> {
        let mut headers = HeaderMap::new();
        if let Some(prior) = &self.prior {
            headers.insert(
                header::IF_MATCH,
                HeaderValue::from_str(&format!("\"{prior}\"")).map_err(|_| invalid())?,
            );
        } else {
            headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        }
        Ok(headers)
    }
}

impl Session<'_> {
    async fn tagged(&mut self, repo: &str, name: &str) -> Result<Tagged, RegistryError> {
        match self.manifest(repo, name).await {
            Ok(m) if m.media_type == INDEX => Tagged::from_bytes(&m.bytes),
            Ok(_) => Err(invalid()),
            Err(RegistryError::NotFound(_)) => Ok(Tagged::absent()),
            Err(error) => Err(error),
        }
    }

    /// Fetch one complete referrers index. Only an absent API selects
    /// the digest-derived index tag. A missing tag means no signatures.
    ///
    /// # Errors
    /// The registry refused the read, returned a partial page or stored
    /// another kind of object at the reserved tag.
    pub async fn referrer_index(
        &mut self,
        repository: &str,
        subject: &Digest,
    ) -> Result<Value, RegistryError> {
        match self.read_referrers(repository, subject, true).await? {
            Some(index) => Ok(index),
            None => Ok(self.tagged(repository, &tag(subject)?).await?.index),
        }
    }

    /// Push an artifact by digest. Check the registry's subject receipt or
    /// append its descriptor to the standard discovery index. Never write a
    /// release tag. The caller must verify discovery before reporting success.
    ///
    /// # Errors
    /// A failed upload, wrong subject, unrelated index or concurrent change.
    pub async fn put_referrer(
        &mut self,
        repo: &str,
        subject: &Digest,
        bytes: &[u8],
    ) -> Result<Digest, RegistryError> {
        let name = tag(subject)?;
        let entry = descriptor(subject, bytes)?;
        let digest = Digest::sha256_of(bytes);
        let response = self
            .put_manifest_bytes(
                repo,
                &digest.to_string(),
                MANIFEST_MEDIA_TYPE,
                bytes,
                HeaderMap::new(),
            )
            .await?;
        if let Some(value) = response.headers().get("oci-subject") {
            if value.as_bytes() != subject.to_string().as_bytes() {
                return Err(invalid());
            }
            return Ok(digest);
        }
        let mut tagged = self.tagged(repo, &name).await?;
        if tagged.append(entry)? {
            let updated = serde_json::to_vec(&tagged.index).map_err(|_| invalid())?;
            if updated.len() > MANIFEST_MAX || self.tagged(repo, &name).await?.prior != tagged.prior
            {
                return Err(RegistryError::Failed(
                    "referrers index too large or changed".into(),
                ));
            }
            self.put_manifest_bytes(repo, &name, INDEX, &updated, tagged.precondition()?)
                .await?;
            if self.tagged(repo, &name).await?.prior != Some(Digest::sha256_of(&updated)) {
                return Err(RegistryError::Failed(
                    "referrers update not confirmed".into(),
                ));
            }
        }
        Ok(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallback_preserves_annotations_and_other_artifacts() {
        let subject = Digest::sha256_of(b"package");
        let mut index = Tagged::absent();
        assert_eq!(index.precondition().unwrap()[header::IF_NONE_MATCH], "*");
        for kind in ["sample/notice", "sample/statement"] {
            let manifest = json!({"schemaVersion":2,"mediaType":MANIFEST_MEDIA_TYPE,"subject":{"digest":subject.to_string()},"artifactType":kind,"annotations":{"test":"yes"}});
            let bytes = serde_json::to_vec(&manifest).unwrap();
            assert!(descriptor(&Digest::sha256_of(b"wrong"), &bytes).is_err());
            let item = descriptor(&subject, &bytes).unwrap();
            assert!(index.append(item.clone()).unwrap());
            assert!(!index.append(item).unwrap());
        }
        let bytes = serde_json::to_vec(&index.index).unwrap();
        let mut read = Tagged::from_bytes(&bytes).unwrap();
        assert!(read.precondition().unwrap().contains_key(header::IF_MATCH));
        assert_eq!(read.index["manifests"][0]["annotations"]["test"], "yes");
        assert_eq!(
            read.index["manifests"][1]["artifactType"],
            "sample/statement"
        );
        let mut changed = read.index["manifests"][1].clone();
        changed["size"] = json!(0);
        assert!(read.append(changed).is_err());
        assert!(Tagged::from_bytes(b"{}").is_err());
        read.index["manifests"][0]["platform"] = json!({"os":"linux"});
        assert!(Tagged::from_bytes(&serde_json::to_vec(&read.index).unwrap()).is_err());
    }
}
