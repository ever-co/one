//! Build fingerprints (decision 18): one SHA-256 over every input that changes what a build
//! produces. A succeeded build with the same fingerprint whose images are still kept is reused
//! instead of run again.
//!
//! Secret values never enter the hash themselves: the caller passes a keyed HMAC of each (so two
//! builds with the same secret share a fingerprint, and the fingerprint reveals nothing).

use std::collections::BTreeMap;

use ever_one_image_registry_api::Platform;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::Strategy;

/// The bump that invalidates every fingerprint when what they cover changes meaning.
const VERSION: &str = "ever-one-build-fingerprint/1";

/// What the source is, by content.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum SourceIdentity {
    /// A Git commit.
    Commit(String),
    /// An uploaded archive's SHA-256.
    Upload(String),
    /// An inline document's hash (H08 decision 28).
    Inline(String),
}

/// Every input of a fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FingerprintInputs {
    /// The source.
    pub source: SourceIdentity,
    /// The resource's directory in the repository.
    pub root_dir: String,
    /// The strategy.
    pub strategy: Strategy,
    /// The strategy's options (the resource's `build` block; key order does not matter).
    pub options: Value,
    /// Plain build arguments.
    pub args: BTreeMap<String, String>,
    /// A keyed HMAC of each build secret's value, by name.
    pub secrets_hmac: BTreeMap<String, String>,
    /// The overlays' hashes, in the order they apply.
    pub overlays: Vec<String>,
    /// The platforms (their order does not matter).
    pub platforms: Vec<Platform>,
    /// What builds it: the detector's version or the builder image's digest.
    pub builder: String,
}

/// JSON with object keys in a fixed order, so two equal documents hash alike however they were
/// written.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                if let Some(v) = map.get(key) {
                    canonical(v, out);
                }
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// One field into the hash, length-prefixed so no two different sequences of fields collide.
fn field(hash: &mut Sha256, name: &str, value: &str) {
    for part in [name, value] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
}

/// The fingerprint of `inputs`: `sha256:<hex>`.
#[must_use]
pub fn fingerprint(inputs: &FingerprintInputs) -> String {
    let mut hash = Sha256::new();
    field(&mut hash, "version", VERSION);
    let (kind, id) = match &inputs.source {
        SourceIdentity::Commit(id) => ("commit", id),
        SourceIdentity::Upload(id) => ("upload", id),
        SourceIdentity::Inline(id) => ("inline", id),
    };
    field(&mut hash, "source", &format!("{kind}:{id}"));
    field(&mut hash, "root_dir", &inputs.root_dir);
    field(&mut hash, "strategy", inputs.strategy.as_str());
    let mut options = String::new();
    canonical(&inputs.options, &mut options);
    field(&mut hash, "options", &options);
    for (name, value) in &inputs.args {
        field(&mut hash, "arg", &format!("{name}={value}"));
    }
    for (name, mac) in &inputs.secrets_hmac {
        field(&mut hash, "secret", &format!("{name}={mac}"));
    }
    for overlay in &inputs.overlays {
        field(&mut hash, "overlay", overlay);
    }
    let mut platforms: Vec<String> = inputs.platforms.iter().map(ToString::to_string).collect();
    platforms.sort();
    platforms.dedup();
    for platform in &platforms {
        field(&mut hash, "platform", platform);
    }
    field(&mut hash, "builder", &inputs.builder);
    format!("sha256:{}", hex::encode(hash.finalize()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_image_registry_api::Platform;
    use serde_json::json;

    use super::{FingerprintInputs, SourceIdentity, fingerprint};
    use crate::Strategy;

    fn inputs() -> FingerprintInputs {
        FingerprintInputs {
            source: SourceIdentity::Commit("0123456789abcdef0123456789abcdef01234567".into()),
            root_dir: "apps/web".into(),
            strategy: Strategy::Dockerfile,
            options: json!({ "dockerfile_path": "Dockerfile", "target": "runtime", "secrets_mode": "mount" }),
            args: BTreeMap::from([("NODE_ENV".into(), "production".into())]),
            secrets_hmac: BTreeMap::from([("NPM_TOKEN".into(), "hmac-1".into())]),
            overlays: vec!["sha256:aa".into(), "sha256:bb".into()],
            platforms: vec![Platform::linux("amd64"), Platform::linux("arm64")],
            builder: "sha256:builder".into(),
        }
    }

    /// A-H11-8: every input moves the fingerprint, one mutation at a time.
    #[test]
    fn every_input_moves_the_fingerprint() {
        type Mutation = Box<dyn Fn(&mut FingerprintInputs)>;
        let base = fingerprint(&inputs());
        assert!(base.starts_with("sha256:") && base.len() == 7 + 64);
        let mutations: Vec<(&str, Mutation)> = vec![
            (
                "commit",
                Box::new(|i| {
                    i.source =
                        SourceIdentity::Commit("1123456789abcdef0123456789abcdef01234567".into());
                }),
            ),
            (
                "source kind",
                Box::new(|i| {
                    i.source =
                        SourceIdentity::Upload("0123456789abcdef0123456789abcdef01234567".into());
                }),
            ),
            ("root_dir", Box::new(|i| i.root_dir = "apps/api".into())),
            ("strategy", Box::new(|i| i.strategy = Strategy::Detect)),
            (
                "an option",
                Box::new(|i| i.options["target"] = json!("build")),
            ),
            (
                "an argument's value",
                Box::new(|i| {
                    i.args.insert("NODE_ENV".into(), "test".into());
                }),
            ),
            (
                "an argument more",
                Box::new(|i| {
                    i.args.insert("API_URL".into(), "x".into());
                }),
            ),
            (
                "a secret's value",
                Box::new(|i| {
                    i.secrets_hmac.insert("NPM_TOKEN".into(), "hmac-2".into());
                }),
            ),
            (
                "a secret more",
                Box::new(|i| {
                    i.secrets_hmac.insert("SENTRY".into(), "hmac-3".into());
                }),
            ),
            (
                "an overlay",
                Box::new(|i| i.overlays.push("sha256:cc".into())),
            ),
            ("overlay order", Box::new(|i| i.overlays.reverse())),
            (
                "a platform",
                Box::new(|i| {
                    i.platforms.pop();
                }),
            ),
            ("the builder", Box::new(|i| i.builder = "detector/2".into())),
        ];
        for (what, change) in mutations {
            let mut changed = inputs();
            change(&mut changed);
            assert_ne!(
                fingerprint(&changed),
                base,
                "changing {what} did not move the fingerprint"
            );
        }
    }

    #[test]
    fn what_does_not_change_the_build_does_not_move_it() {
        let base = fingerprint(&inputs());
        let mut same = inputs();
        same.options = json!({ "secrets_mode": "mount", "target": "runtime", "dockerfile_path": "Dockerfile" });
        same.platforms.reverse();
        same.platforms.push(Platform::linux("x86_64"));
        assert_eq!(
            fingerprint(&same),
            base,
            "key order and platform order or repeats"
        );
        // Fields are length-prefixed: moving characters between two fields is a different input.
        let mut a = inputs();
        a.args = BTreeMap::from([("A".into(), "BC".into())]);
        let mut b = inputs();
        b.args = BTreeMap::from([("AB".into(), "C".into())]);
        assert_eq!(fingerprint(&a), fingerprint(&a.clone()));
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }
}
