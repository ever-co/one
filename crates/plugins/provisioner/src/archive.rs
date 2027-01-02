//! The archive store seam (spec 019 decision 17): Ever One's object storage for workspace exports,
//! their manifests and hand-over copies. The S3 client is `ever-one-s3` (moved there for backups,
//! spec 036 / H15 decision 3, behaviour unchanged); its fake is the S3 double in
//! `ever-one-provisioner-mocks`. Callers never hold a credential for it: uploads and downloads go
//! through presigned URLs.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

pub(crate) use ever_one_s3::S3Error as StoreError;
#[cfg(test)]
use ever_one_s3::tags;
use serde::Deserialize;

/// One store (`provisioner.archive.stores[]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreSettings {
    /// A name exports record (stable: renaming a store orphans its exports).
    pub name: String,
    /// The residency codes it serves (`*` = any); an export goes to the store serving its machine's
    /// target (PS §8.4).
    pub residency_codes: Vec<String>,
    /// `https://fsn1.your-objectstorage.com`, `http://127.0.0.1:9553`.
    pub endpoint: String,
    /// The signing region (Hetzner: the location; `us-east-1` for MinIO).
    pub region: String,
    /// The bucket (`ever-one-archive-<region>`).
    pub bucket: String,
    /// The variable holding the access key id.
    pub access_key_env: String,
    /// The variable holding the secret key.
    pub secret_key_env: String,
    /// Path-style addressing (`<endpoint>/<bucket>/<key>`, the default) or virtual-hosted.
    #[serde(default = "yes")]
    pub path_style: bool,
}

const fn yes() -> bool {
    true
}

/// The archive (`provisioner.archive`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSettings {
    /// The stores.
    pub stores: Vec<StoreSettings>,
    /// Part size of the presigned multipart upload, MiB (decision 5: 128; at least 5).
    #[serde(default = "part_size_mb")]
    pub part_size_mb: u64,
    /// Part URLs per export (256 → 32 GiB at 128 MiB).
    #[serde(default = "max_parts")]
    pub max_parts: u32,
    /// How long the upload URLs live, seconds (6 h).
    #[serde(default = "upload_ttl")]
    pub upload_ttl_s: u64,
    /// Verification time limit: this plus `verify_per_gb_s` per GB (PS §7.6 E3: 10 min + 2 min/GB).
    #[serde(default = "ten_minutes")]
    pub verify_timeout_s: u64,
    /// Added per GB of ciphertext.
    #[serde(default = "two_minutes")]
    pub verify_per_gb_s: u64,
    /// How often Ever One's own retention runs, seconds (PS §7.8: daily).
    #[serde(default = "a_day")]
    pub retention_interval_s: u64,
    /// Days after `retention_until` before Ever One wipes on its own (PS §7.8: 7).
    #[serde(default = "seven")]
    pub retention_grace_days: u32,
}

const fn part_size_mb() -> u64 {
    128
}
const fn max_parts() -> u32 {
    256
}
const fn upload_ttl() -> u64 {
    6 * 3600
}
const fn ten_minutes() -> u64 {
    600
}
const fn two_minutes() -> u64 {
    120
}
const fn a_day() -> u64 {
    86_400
}
const fn seven() -> u32 {
    7
}

impl ArchiveSettings {
    /// Checks the settings.
    ///
    /// # Errors
    /// What is wrong, by name.
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.stores.is_empty() {
            return Err("archive.stores needs at least one store".to_owned());
        }
        let mut names = std::collections::BTreeSet::new();
        for s in &self.stores {
            if !names.insert(&s.name) {
                return Err(format!("archive store `{}` is listed twice", s.name));
            }
            if !(s.endpoint.starts_with("https://") || s.endpoint.starts_with("http://")) {
                return Err(format!(
                    "archive store `{}`: endpoint must be http(s)",
                    s.name
                ));
            }
            if s.bucket.is_empty() || s.residency_codes.is_empty() {
                return Err(format!(
                    "archive store `{}`: bucket and residency_codes are required",
                    s.name
                ));
            }
        }
        if !(5..=256).contains(&self.part_size_mb) {
            return Err(
                "archive.part_size_mb is 5–256 (S3's minimum; the runtime holds one part in memory)"
                    .to_owned(),
            );
        }
        if self.max_parts == 0 || self.max_parts > 10_000 {
            return Err("archive.max_parts is 1–10000".to_owned());
        }
        if !(60..=7 * 86_400).contains(&self.upload_ttl_s) {
            return Err("archive.upload_ttl_s is 60–604800 (SigV4's limit)".to_owned());
        }
        if self.retention_interval_s == 0 || self.verify_timeout_s == 0 {
            return Err("archive intervals must be positive".to_owned());
        }
        Ok(())
    }

    /// The part size in bytes.
    pub(crate) const fn part_size(&self) -> u64 {
        self.part_size_mb * 1024 * 1024
    }

    /// The verification time limit for an object of `bytes`.
    pub(crate) fn verify_limit(&self, bytes: u64) -> Duration {
        let gb = bytes.div_ceil(1_000_000_000);
        Duration::from_secs(
            self.verify_timeout_s
                .saturating_add(self.verify_per_gb_s.saturating_mul(gb)),
        )
    }
}

/// A store's keys, read from the variables its settings name at each request (a rotated key takes
/// effect at once).
struct EnvSecrets {
    access_key_env: String,
    secret_key_env: String,
}

impl ever_one_s3::Secrets for EnvSecrets {
    fn keys(&self) -> Result<(String, String), StoreError> {
        let read = |name: &str| {
            ever_one_plugin_api::env::operator_named(&crate::MANIFEST, name)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| StoreError::new(format!("{name} is not set")))
        };
        Ok((read(&self.access_key_env)?, read(&self.secret_key_env)?))
    }
}

/// An S3-compatible store: the shared client, and the residency codes it serves.
pub(crate) struct S3Store {
    pub(crate) name: String,
    client: ever_one_s3::Client,
    residency_codes: Vec<String>,
}

impl std::ops::Deref for S3Store {
    type Target = ever_one_s3::Client;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl std::fmt::Debug for S3Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Store")
            .field("name", &self.name)
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl S3Store {
    /// A store over `http` (a client without a total timeout: objects stream for minutes).
    pub(crate) fn new(http: reqwest::Client, settings: StoreSettings) -> Result<Self, String> {
        let client = ever_one_s3::Client::new(
            http,
            ever_one_s3::Endpoint {
                name: settings.name.clone(),
                endpoint: settings.endpoint.clone(),
                region: settings.region.clone(),
                bucket: settings.bucket.clone(),
                path_style: settings.path_style,
            },
            Arc::new(EnvSecrets {
                access_key_env: settings.access_key_env.clone(),
                secret_key_env: settings.secret_key_env.clone(),
            }),
        )
        .map_err(|e| format!("archive {e}"))?;
        Ok(Self {
            name: settings.name,
            client,
            residency_codes: settings.residency_codes,
        })
    }

    /// Whether this store serves a target with these residency codes.
    pub(crate) fn serves(&self, residencies: &[String]) -> bool {
        self.residency_codes.iter().any(|c| residencies.contains(c))
    }

    /// Whether this store serves anything (`*`).
    pub(crate) fn serves_any(&self) -> bool {
        self.residency_codes.iter().any(|c| c == "*")
    }
}

/// The installation's stores and settings.
pub(crate) struct Archive {
    pub(crate) settings: ArchiveSettings,
    stores: BTreeMap<String, Arc<S3Store>>,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Archive")
            .field("stores", &self.stores.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Archive {
    /// Builds the stores.
    pub(crate) fn build(
        settings: &ArchiveSettings,
        http: &reqwest::Client,
    ) -> Result<Self, String> {
        let mut stores = BTreeMap::new();
        for s in &settings.stores {
            stores.insert(
                s.name.clone(),
                Arc::new(S3Store::new(http.clone(), s.clone())?),
            );
        }
        Ok(Self {
            settings: settings.clone(),
            stores,
        })
    }

    /// The names of this installation's stores: recovery, retention and wipes act only on exports
    /// kept there (two installations, or two test apps, may share a database; spec 018 decision 22).
    pub(crate) fn names(&self) -> Vec<String> {
        self.stores.keys().cloned().collect()
    }

    /// A store by name.
    pub(crate) fn store(&self, name: &str) -> Option<Arc<S3Store>> {
        self.stores.get(name).cloned()
    }

    /// The store serving a target with these residency codes (decision 17): the first that names
    /// one of them, else one with `*`.
    pub(crate) fn store_for(&self, residencies: &[String]) -> Option<Arc<S3Store>> {
        self.settings
            .stores
            .iter()
            .filter_map(|s| self.stores.get(&s.name))
            .find(|s| s.serves(residencies))
            .or_else(|| {
                self.settings
                    .stores
                    .iter()
                    .filter_map(|s| self.stores.get(&s.name))
                    .find(|s| s.serves_any())
            })
            .cloned()
    }

    /// Every store's endpoint (the outbound allow-list).
    pub(crate) fn endpoints(settings: &ArchiveSettings) -> Vec<String> {
        settings.stores.iter().map(|s| s.endpoint.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{ArchiveSettings, StoreSettings, tags};

    #[test]
    fn xml_tags_are_read_and_unescaped() {
        let xml = "<R><Part><PartNumber>1</PartNumber><ETag>&quot;ab&quot;</ETag></Part><Part><PartNumber>2</PartNumber><ETag>&quot;cd&quot;</ETag></Part></R>";
        let parts = tags(xml, "Part");
        assert_eq!(parts.len(), 2);
        assert_eq!(tags(&parts[1], "ETag"), vec!["\"cd\"".to_owned()]);
    }

    fn store(name: &str, codes: &[&str]) -> StoreSettings {
        StoreSettings {
            name: name.into(),
            residency_codes: codes.iter().map(|c| (*c).to_owned()).collect(),
            endpoint: "http://127.0.0.1:9553".into(),
            region: "us-east-1".into(),
            bucket: "b".into(),
            access_key_env: "A".into(),
            secret_key_env: "S".into(),
            path_style: true,
        }
    }

    #[test]
    fn settings_are_checked_and_stores_chosen_by_residency() {
        let settings: ArchiveSettings =
            serde_json::from_value(serde_json::json!({ "stores": [] })).unwrap();
        assert!(settings.check().is_err());
        let settings = ArchiveSettings {
            stores: vec![
                store("eu", &["eu", "eu-de"]),
                store("home", &["homelab"]),
                store("any", &["*"]),
            ],
            ..serde_json::from_value(serde_json::json!({ "stores": [] })).unwrap()
        };
        assert!(settings.check().is_ok());
        assert_eq!(settings.part_size(), 128 * 1024 * 1024);
        let archive = super::Archive::build(&settings, &reqwest::Client::new()).unwrap();
        let pick = |codes: &[&str]| {
            archive
                .store_for(&codes.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>())
                .map(|s| s.name.clone())
        };
        assert_eq!(pick(&["eu-de"]).as_deref(), Some("eu"));
        assert_eq!(pick(&["homelab"]).as_deref(), Some("home"));
        assert_eq!(pick(&["us-east"]).as_deref(), Some("any"));
        let twice = ArchiveSettings {
            stores: vec![store("a", &["*"]), store("a", &["eu"])],
            ..settings.clone()
        };
        assert!(twice.check().is_err());
        // S3's smallest part, and the largest the runtime takes (spec 019 decision 40).
        for (part_size_mb, taken) in [(4, false), (5, true), (256, true), (257, false)] {
            let sized = ArchiveSettings {
                part_size_mb,
                ..settings.clone()
            };
            assert_eq!(sized.check().is_ok(), taken, "{part_size_mb}");
        }
    }
}
