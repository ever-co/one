//! The check before a push (decision 15): a build with secrets is first built into an OCI layout
//! on the client, and [`scan`] looks there for each secret's value: in every image's config (its
//! environment, labels, history, entrypoint and command) and in every text file under 1 MiB of
//! every layer. A hit fails the build with the secret's name and where it was, never the value.
//!
//! Values shorter than [`VALUE_MIN`] characters are not looked for: they would be found
//! everywhere.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use ever_one_build_api::Sensitive;
use serde_json::Value;

/// The largest file of a layer that is read.
pub const FILE_MAX: u64 = 1024 * 1024;
/// The shortest secret value looked for.
pub const VALUE_MIN: usize = 6;
/// The largest manifest, config or attestation read.
const JSON_MAX: u64 = 16 * 1024 * 1024;
/// A file with a NUL byte in its first bytes is not text.
const TEXT_PROBE: usize = 8 * 1024;

/// A secret found in the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    /// The secret's name.
    pub name: String,
    /// Where: `the image config`, or a layer's file.
    pub place: String,
}

impl Leak {
    /// In words, for the build's outcome.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "the build secret `{}` is in the image ({}): mount it in the steps that use it, never copy or echo it into a file or a variable of the image",
            self.name, self.place
        )
    }
}

/// The first secret of `secrets` found in the OCI layout at `layout`, or `None`.
///
/// # Errors
/// A layout that cannot be read, in words.
pub fn scan(layout: &Path, secrets: &BTreeMap<String, Sensitive>) -> Result<Option<Leak>, String> {
    let values: Vec<(&str, &[u8])> = secrets
        .iter()
        .filter(|(_, v)| v.expose().chars().count() >= VALUE_MIN)
        .map(|(name, v)| (name.as_str(), v.expose().as_bytes()))
        .collect();
    if values.is_empty() {
        return Ok(None);
    }
    let index = json(&layout.join("index.json"))?;
    let mut layer = 0_usize;
    walk(layout, &index, &values, &mut layer)
}

fn walk(
    layout: &Path,
    node: &Value,
    values: &[(&str, &[u8])],
    layer: &mut usize,
) -> Result<Option<Leak>, String> {
    for child in node
        .get("manifests")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    {
        let doc = json(&blob(layout, child)?)?;
        if doc.get("manifests").is_some() {
            if let Some(leak) = walk(layout, &doc, values, layer)? {
                return Ok(Some(leak));
            }
            continue;
        }
        if let Some(config) = doc.get("config") {
            let config = json(&blob(layout, config)?)?;
            if let Some(name) = in_strings(&config, values) {
                return Ok(Some(Leak {
                    name: name.to_owned(),
                    place: "the image config: its environment, labels, history or command".into(),
                }));
            }
        }
        for descriptor in doc
            .get("layers")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
        {
            *layer += 1;
            let media = descriptor
                .get("mediaType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let path = blob(layout, descriptor)?;
            let found = if media.contains("tar") {
                in_layer(&path, media, values)?
            } else {
                // An attestation (in-toto JSON) or another artefact: read as text.
                in_file(&path, values)?.map(|name| (name, String::new()))
            };
            if let Some((name, file)) = found {
                let place = if file.is_empty() {
                    format!("layer {layer}")
                } else {
                    format!("layer {layer}, /{}", file.trim_start_matches("./"))
                };
                return Ok(Some(Leak {
                    name: name.to_owned(),
                    place,
                }));
            }
        }
    }
    Ok(None)
}

/// The path of a descriptor's blob in the layout.
fn blob(layout: &Path, descriptor: &Value) -> Result<PathBuf, String> {
    let digest = descriptor
        .get("digest")
        .and_then(Value::as_str)
        .ok_or("a descriptor without a digest")?;
    let (algorithm, hex) = digest
        .split_once(':')
        .filter(|(a, h)| {
            !a.is_empty()
                && a.bytes().all(|b| b.is_ascii_alphanumeric())
                && !h.is_empty()
                && h.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .ok_or_else(|| format!("`{digest}` is not a digest"))?;
    Ok(layout.join("blobs").join(algorithm).join(hex))
}

fn json(path: &Path) -> Result<Value, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(JSON_MAX)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// The first secret whose value is in one of the document's strings.
fn in_strings<'a>(value: &Value, values: &[(&'a str, &[u8])]) -> Option<&'a str> {
    match value {
        Value::String(s) => values
            .iter()
            .find(|(_, v)| contains(s.as_bytes(), v))
            .map(|(name, _)| *name),
        Value::Array(items) => items.iter().find_map(|v| in_strings(v, values)),
        Value::Object(map) => map.iter().find_map(|(k, v)| {
            in_strings(&Value::String(k.clone()), values).or_else(|| in_strings(v, values))
        }),
        _ => None,
    }
}

/// A whole small file read as text.
fn in_file<'a>(path: &Path, values: &[(&'a str, &[u8])]) -> Result<Option<&'a str>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(JSON_MAX)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(values
        .iter()
        .find(|(_, v)| contains(&bytes, v))
        .map(|(name, _)| *name))
}

/// The first secret in a text file of a layer, and the file.
fn in_layer<'a>(
    path: &Path,
    media: &str,
    values: &[(&'a str, &[u8])],
) -> Result<Option<(&'a str, String)>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let reader = std::io::BufReader::new(file);
    let reader: Box<dyn Read> = if media.contains("gzip") {
        Box::new(flate2::read::GzDecoder::new(reader))
    } else if media.contains("zstd") {
        Box::new(
            ruzstd::decoding::StreamingDecoder::new(reader)
                .map_err(|e| format!("a zstd layer: {e}"))?,
        )
    } else {
        Box::new(reader)
    };
    let mut tar = tar::Archive::new(reader);
    let entries = tar.entries().map_err(|e| format!("a layer: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("a layer: {e}"))?;
        if !entry.header().entry_type().is_file() || entry.size() > FILE_MAX {
            continue;
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| format!("a layer: {e}"))?;
        if bytes[..bytes.len().min(TEXT_PROBE)].contains(&0) {
            continue;
        }
        if let Some((name, _)) = values.iter().find(|(_, v)| contains(&bytes, v)) {
            let file = entry
                .path()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            return Ok(Some((name, file)));
        }
    }
    Ok(None)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// An OCI layout for tests: one image whose config has `env`, with one gzip layer of `files`.
#[cfg(test)]
pub(crate) fn test_layout(dir: &Path, env: &[&str], files: &[(&str, &str)]) {
    use sha2::{Digest as _, Sha256};
    use std::io::Write as _;
    let put = |bytes: &[u8]| -> String {
        let hex = hex::encode(Sha256::digest(bytes));
        let at = dir.join("blobs/sha256");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join(&hex), bytes).unwrap();
        format!("sha256:{hex}")
    };
    let mut tar = tar::Builder::new(Vec::new());
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, text.as_bytes()).unwrap();
    }
    let tar = tar.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    let layer = put(&gz.finish().unwrap());
    let config = put(serde_json::json!({
        "architecture": "amd64", "os": "linux",
        "config": { "Env": env, "Labels": { "org.example": "x" } },
        "history": [{ "created_by": "RUN make" }],
    })
    .to_string()
    .as_bytes());
    let manifest = put(
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "mediaType": "application/vnd.oci.image.config.v1+json", "digest": config, "size": 1 },
            "layers": [{ "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer, "size": 1 }],
        })
        .to_string()
        .as_bytes(),
    );
    let index = serde_json::json!({
        "schemaVersion": 2,
        "manifests": [{ "mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest, "size": 1 }],
    });
    std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
    std::fs::write(dir.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
}

#[cfg(test)]
mod tests {
    use ever_one_build_api::Sensitive;

    use super::{scan, test_layout};

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ever-build-scan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn secrets() -> std::collections::BTreeMap<String, Sensitive> {
        std::collections::BTreeMap::from([
            ("NPM_TOKEN".into(), Sensitive::new("npm_s3cr3t_value")),
            ("SHORT".into(), Sensitive::new("abc")),
        ])
    }

    #[test]
    fn a_clean_image_passes() {
        let d = dir("clean");
        test_layout(
            &d,
            &["PATH=/usr/bin", "NODE_ENV=production"],
            &[("app/index.js", "console.log('abc')\n")],
        );
        // `abc` is too short to look for.
        assert_eq!(scan(&d, &secrets()).unwrap(), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_value_in_a_layers_file_names_the_secret_and_the_file_never_the_value() {
        let d = dir("file");
        test_layout(
            &d,
            &["PATH=/usr/bin"],
            &[
                ("app/index.js", "ok\n"),
                (
                    "root/.npmrc",
                    "//registry.npmjs.org/:_authToken=npm_s3cr3t_value\n",
                ),
            ],
        );
        let leak = scan(&d, &secrets()).unwrap().unwrap();
        assert_eq!(leak.name, "NPM_TOKEN");
        assert_eq!(leak.place, "layer 1, /root/.npmrc");
        assert!(!leak.message().contains("npm_s3cr3t_value"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_value_in_the_config_is_found() {
        let d = dir("config");
        test_layout(&d, &["TOKEN=npm_s3cr3t_value"], &[("app/index.js", "ok\n")]);
        let leak = scan(&d, &secrets()).unwrap().unwrap();
        assert_eq!(leak.name, "NPM_TOKEN");
        assert!(leak.place.starts_with("the image config"));
        assert!(scan(&d.join("missing"), &secrets()).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn binary_and_large_files_are_not_read() {
        let d = dir("binary");
        let big = format!("{}npm_s3cr3t_value", "x".repeat(1024 * 1024 + 1));
        let binary = "\0\0ELFnpm_s3cr3t_value";
        test_layout(&d, &[], &[("bin/app", binary), ("data/big.txt", &big)]);
        assert_eq!(scan(&d, &secrets()).unwrap(), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
