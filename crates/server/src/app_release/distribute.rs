//! CI distribution of the same signed attachment the independent installer consumes.
//! The default verification is offline. The optional workspace check uses public releases.
//! Explicit OCI operations use only the named registry and the supplied public key.
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{LIMIT, Source, github, publisher, read_file};

#[derive(Debug, clap::Args)]
pub(crate) struct Verify {
    #[command(flatten)]
    artifact: Artifact,
    #[command(flatten)]
    oci: super::registry::Pull,
    /// Check a local packing record against this attachment and key.
    #[arg(long, conflicts_with_all=["registry","workspace"],value_name="FILE")]
    records_file: Option<PathBuf>,
    /// Require verified packing records from the registry.
    #[arg(long, requires = "registry")]
    require_records: bool,
    /// Save the verified registry records to a new file.
    #[arg(long, requires = "registry", value_name = "FILE")]
    records_out: Option<PathBuf>,
    /// Verify with an independently trusted P-256 public key.
    #[arg(long, required_unless_present = "workspace")]
    publisher_key: Option<PathBuf>,
    /// Check a public GitHub release with this One workspace (sends the signed attachment).
    #[arg(long, value_name = "WORKSPACE_ID",conflicts_with_all=["publisher_key","release_file","previous","previous_digest"])]
    workspace: Option<String>,
}

#[derive(Debug, clap::Args)]
struct Artifact {
    /// Public repository URL, optionally with the exact /releases/tag/VERSION.
    repository: String,
    /// Signed file produced by app pack. Defaults to ever-app-release.json for offline checks.
    #[arg(long)]
    release_file: Option<PathBuf>,
    /// Require the exact S6 sha256:… package digest.
    #[arg(long)]
    digest: Option<String>,
    /// Compare against this earlier signed attachment from the same repository and publisher.
    #[arg(long, requires = "previous_digest", value_name = "FILE")]
    previous: Option<PathBuf>,
    /// Trusted S6 package digest of the earlier release.
    #[arg(long, requires = "previous", value_name = "SHA256")]
    previous_digest: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct Publish {
    #[command(flatten)]
    artifact: Artifact,
    #[command(flatten)]
    oci: super::registry::Access,
    /// Trusted P-256 public key.
    #[arg(long)]
    publisher_key: PathBuf,
    /// Review the release and destination. Upload nothing.
    #[arg(long, conflicts_with = "yes")]
    dry_run: bool,
    /// Upload the verified release. Only GitHub publication reads `GH_TOKEN`.
    #[arg(long)]
    yes: bool,
}

struct Checked {
    source: Source,
    tag: String,
    commit: String,
    attachment: String,
    pem: String,
    bytes: Vec<u8>,
    report: Value,
}

impl Artifact {
    fn check(&self, publisher_key: &Path) -> Result<Checked> {
        let bytes = read_file(
            self.release_file
                .as_deref()
                .unwrap_or_else(|| Path::new(github::ASSET)),
            LIMIT,
        )?;
        let pem = String::from_utf8(read_file(publisher_key, 4096)?)?;
        self.check_bytes(Source::parse(&self.repository)?, pem, bytes)
    }

    fn check_bytes(&self, source: Source, pem: String, bytes: Vec<u8>) -> Result<Checked> {
        let (verified, review) = match (&self.previous, &self.previous_digest) {
            (Some(path), Some(pin)) => {
                let prior = read_file(path, LIMIT)?;
                let (checked, review) =
                    ever_one_app_release::inspect_upgrade(&source, &bytes, &pem, &prior, pin)?;
                (checked, Some(review))
            }
            (None, None) => (
                ever_one_app_release::inspect(&source, source.tag(), &bytes, &pem)?,
                None,
            ),
            _ => bail!("supply both --previous and --previous-digest"),
        };
        ensure!(
            self.digest.as_ref().is_none_or(|d| d == &verified.digest),
            "release differs from the requested digest"
        );
        let commit = verified.config.commit.context("missing publisher commit")?;
        let attachment = format!("sha256:{}", hex::encode(Sha256::digest(&bytes)));
        let mut report = json!({
            "status":"verified", "repository":source.repository(), "tag": verified.tag,
            "name": verified.config.name, "version":verified.config.version,
            "form":verified.config.form.name(), "commit":commit, "package":verified.digest,
            "publisherFingerprint":publisher::fingerprint(&pem)?, "attachment":attachment,
            "size":bytes.len(), "image":verified.image, "assets":verified.assets,
            "migrations":verified.config.migrations.map(|m|m.files).unwrap_or_default(),
            "tools":verified.tools
        });
        if let Some(review) = review {
            report["review"] = review;
        }
        Ok(Checked {
            source,
            tag: verified.tag,
            commit,
            attachment,
            pem,
            bytes,
            report,
        })
    }
}

impl Verify {
    pub(crate) fn run(self) -> Result<i32> {
        let input = self.artifact;
        let result = match (self.publisher_key, self.workspace) {
            (Some(key), None) if self.oci.registry.is_some() => tokio::runtime::Handle::current()
                .block_on(async {
                    let source = Source::parse(&input.repository)?;
                    let pem = String::from_utf8(read_file(&key, 4096)?)?;
                    let fetched = self
                        .oci
                        .fetch(&source, &pem, input.digest.as_deref())
                        .await?;
                    let mut report = input.check_bytes(source, pem, fetched.bytes)?.report;
                    report["registry"] = json!(self.oci.registry);
                    report["signatureDigest"] = json!(fetched.signature);
                    if let Some(records) = fetched.summary {
                        report["records"] = records;
                    } else {
                        ensure!(
                            !self.require_records && self.records_out.is_none(),
                            "no signed packing records in this publication"
                        );
                    }
                    if let Some(file) = &self.records_out {
                        crate::app_author::create_file(
                            file,
                            &fetched.records.context("missing packing records")?,
                            false,
                        )?;
                    }
                    Ok(report)
                }),
            (Some(pem), None) => input.check(&pem).and_then(|mut checked| {
                if let Some(file) = self.records_file.as_deref() {
                    let body = read_file(file, ever_one_app_release::records::LIMIT)?;
                    checked.report["records"] = ever_one_app_release::records::check(
                        &checked.source,
                        &checked.bytes,
                        &checked.pem,
                        &body,
                    )?;
                }
                Ok(checked.report)
            }),
            (None, Some(workspace)) => tokio::runtime::Handle::current().block_on(
                super::workspace::check(&workspace, &input.repository, input.digest.as_deref()),
            ),
            _ => bail!(
                "choose --publisher-key for an offline check or --workspace for a public release"
            ),
        };
        finish(input.json, result)
    }
}

fn finish(json: bool, result: Result<Value>) -> Result<i32> {
    match result {
        Ok(report) => {
            super::output(json, &report)?;
            Ok(0)
        }
        Err(e) if json => {
            writeln!(
                std::io::stdout(),
                "{}",
                json!({"status":"refused","reason":e.to_string()})
            )?;
            Ok(2)
        }
        Err(e) => Err(e),
    }
}

impl Publish {
    pub(crate) fn run(self) -> Result<i32> {
        // The author CLI dispatches on a blocking worker, including file checks.
        let result = self
            .artifact
            .check(&self.publisher_key)
            .and_then(|checked| {
                let handle = tokio::runtime::Handle::current();
                if self.oci.registry.is_some() {
                    return handle.block_on(self.oci.publish(
                        &checked.source,
                        &checked.bytes,
                        &checked.pem,
                        checked.report,
                        self.yes,
                    ));
                }
                handle.block_on(checked.publish(self.yes))
            });
        finish(self.artifact.json, result)
    }
}

#[derive(Deserialize)]
struct Destination {
    id: u64,
    draft: bool,
    tag_name: String,
    upload_url: String,
    immutable: bool,
    assets: Vec<Uploaded>,
}

#[derive(Deserialize)]
struct Uploaded {
    id: u64,
    name: String,
    size: usize,
    state: String,
    digest: Option<String>,
}

impl Checked {
    fn matches(&self, asset: &Uploaded) -> bool {
        asset.id > 0
            && asset.name == github::ASSET
            && asset.state == "uploaded"
            && asset.size == self.bytes.len()
            && asset.digest.as_ref() == Some(&self.attachment)
    }

    /// The API tells us the URL template. Compare with the exact trusted uploads host before a write.
    fn destination(&self, release: &Destination) -> Result<Option<String>> {
        ensure!(
            release.id > 0 && !release.draft && release.tag_name == self.tag,
            "expected the signed tag on a published release"
        );
        let mut assets = release
            .assets
            .iter()
            .filter(|a| a.name.eq_ignore_ascii_case(github::ASSET));
        if let Some(asset) = assets.next() {
            ensure!(
                assets.next().is_none() && self.matches(asset),
                "another attachment already exists; publish a new version"
            );
            return Ok(None);
        }
        ensure!(
            !release.immutable,
            "this release is immutable; attach the file before publishing"
        );
        let url = format!(
            "https://uploads.github.com/repos/{}/releases/{}/assets",
            self.source.slug(),
            release.id
        );
        ensure!(
            release
                .upload_url
                .strip_suffix("{?name,label}")
                .is_some_and(|p| p.eq_ignore_ascii_case(&url)),
            "unexpected release upload destination"
        );
        Ok(Some(format!("{url}?name={}", github::ASSET)))
    }

    async fn publish(mut self, yes: bool) -> Result<Value> {
        let client = Source::client()?;
        let base = format!("https://api.github.com/repos/{}", self.source.slug());
        let release: Destination =
            metadata(&client, &format!("{base}/releases/tags/{}", self.tag)).await?;
        let commit = resolve_tag(&self.tag, async |suffix: String| {
            metadata(&client, &format!("{base}/{suffix}")).await
        })
        .await?;
        ensure!(
            commit == self.commit,
            "the release tag and signed source commit differ"
        );
        let url = self.destination(&release)?;
        let Some(url) = url else {
            self.report["status"] = json!("unchanged");
            return Ok(self.report);
        };
        if !yes {
            self.report["status"] = json!("planned");
            self.report["next"] = json!("Review the release and repeat with --yes to attach it.");
            return Ok(self.report);
        }
        // Consent, commit and destination are checked before reading the dedicated CI credential.
        let token = std::env::var("GH_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .context("provide GH_TOKEN with write access to this release")?;
        let result = upload(&client, &url, &token, &self.bytes).await?;
        ensure!(
            self.matches(&result),
            "upload receipt differs; inspect the release before retrying"
        );
        self.report["status"] = json!("published");
        Ok(self.report)
    }
}

async fn metadata<T: serde::de::DeserializeOwned>(client: &Client, url: &str) -> Result<T> {
    let resp = client
        .get(url)
        .header("accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("could not reach GitHub"))?;
    ensure!(
        resp.status() == StatusCode::OK,
        "public tag or release unavailable (HTTP {})",
        resp.status().as_u16()
    );
    let bytes = github::bounded(resp, 2 * 1024 * 1024).await?;
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid release or tag metadata"))
}

async fn resolve_tag(
    tag: &str,
    mut fetch: impl AsyncFnMut(String) -> Result<Value>,
) -> Result<String> {
    ensure!(github::valid_tag(tag), "invalid version tag");
    let mut entry = fetch(format!("git/ref/tags/{tag}")).await?;
    ensure!(
        entry["ref"] == format!("refs/tags/{tag}"),
        "tag lookup mismatch"
    );
    for _ in 0..5 {
        let sha = entry["object"]["sha"]
            .as_str()
            .filter(|s| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            .context("invalid object id")?;
        match entry["object"]["type"].as_str() {
            Some("commit") => return Ok(sha.to_owned()),
            Some("tag") => entry = fetch(format!("git/tags/{sha}")).await?,
            _ => bail!("expected a tag pointing at a commit"),
        }
    }
    bail!("too many nested tag objects")
}

async fn upload(client: &Client, url: &str, token: &str, bytes: &[u8]) -> Result<Uploaded> {
    let resp = client
        .post(url)
        .bearer_auth(token)
        .header("content-type", "application/octet-stream")
        .body(bytes.to_vec())
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("upload unconfirmed; inspect the release before retrying"))?;
    ensure!(
        resp.status() == StatusCode::CREATED,
        "attachment not confirmed (HTTP {}); existing assets will not be replaced",
        resp.status().as_u16()
    );
    let body = github::bounded(resp, 64 * 1024).await?;
    serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("invalid upload receipt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Checked {
        Checked {
            source: Source::parse("https://github.com/acme/paper").unwrap(),
            tag: "v1.0.0".to_owned(),
            commit: "a".repeat(40),
            bytes: b"content".to_vec(),
            attachment: "sha256:known".into(),
            pem: String::new(),
            report: json!({}),
        }
    }

    #[test]
    fn only_a_matching_public_release_can_receive_an_attachment() {
        let checked = example();
        let base = "https://uploads.github.com/repos/Acme/Paper/releases/12/assets";
        let mut dest = Destination {
            id: 12,
            tag_name: checked.tag.clone(),
            draft: false,
            immutable: false,
            assets: Vec::new(),
            upload_url: format!("{base}{{?name,label}}"),
        };
        assert_eq!(
            checked.destination(&dest).unwrap().unwrap(),
            "https://uploads.github.com/repos/acme/paper/releases/12/assets?name=ever-app-release.json"
        );
        dest.draft = true;
        assert!(checked.destination(&dest).is_err());
        dest.draft = false;
        dest.immutable = true;
        assert!(checked.destination(&dest).is_err());
        dest.immutable = false;
        dest.upload_url = "https://other.invalid/example".into();
        assert!(checked.destination(&dest).is_err());
        dest.assets.push(Uploaded {
            id: 14,
            name: github::ASSET.into(),
            size: checked.bytes.len(),
            state: "uploaded".into(),
            digest: Some(checked.attachment.clone()),
        });
        assert!(checked.destination(&dest).unwrap().is_none());
        dest.assets[0].digest = None;
        assert!(checked.destination(&dest).is_err());
    }

    #[tokio::test]
    async fn annotated_tags_are_checked_to_their_commit() {
        let expected = "a".repeat(40);
        let tag = "b".repeat(40);
        let commit = resolve_tag("v1", async |suffix: String| {
            if suffix == "git/ref/tags/v1" {
                Ok(json!({"ref":"refs/tags/v1", "object":{"type":"tag","sha":tag}}))
            } else {
                assert_eq!(suffix, format!("git/tags/{tag}"));
                Ok(json!({"object":{"type":"commit","sha":expected}}))
            }
        })
        .await
        .unwrap();
        assert_eq!(commit, expected);
        let mismatch = resolve_tag("v1", async |_| Ok(json!({"ref":"refs/heads/v1"}))).await;
        assert!(mismatch.is_err());
    }

    #[tokio::test]
    async fn upload_writes_exact_bytes_and_requires_a_receipt() {
        use axum::{Json, Router, body::Bytes, http::HeaderMap, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/attachment",
            post(|headers: HeaderMap, body: Bytes| async move {
                assert_eq!(headers["content-type"], "application/octet-stream");
                assert_eq!(headers["authorization"], "Bearer test-only");
                assert_eq!(body.as_ref(), b"content");
                (
                    StatusCode::CREATED,
                    Json(json!({"id":14, "state":"uploaded","size":7,
                "name":github::ASSET, "digest":"sha256:known"})),
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let checked = example();
        let uploaded = upload(
            &Source::client().unwrap(),
            &format!("http://{address}/attachment"),
            "test-only",
            &checked.bytes,
        )
        .await
        .unwrap();
        assert!(checked.matches(&uploaded));
        server.abort();
    }
}
