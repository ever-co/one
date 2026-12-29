//! Public repository discovery only. Never send One credentials to a release host.
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use reqwest::{Client, StatusCode, Url, header, redirect};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::LIMIT;

pub(super) const ASSET: &str = "ever-app-release.json";
const PREFIX: &str = "https://github.com/";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Source {
    pub slug: String,
    pub tag: Option<String>,
}

pub(super) fn valid_tag(tag: &str) -> bool {
    (1..=128).contains(&tag.len())
        && tag
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
        && !tag.contains("..")
        && !tag.ends_with('.')
}

impl Source {
    pub(super) fn parse(raw: &str) -> Result<Self> {
        // Parse the original spelling, before a URL parser can fold '..' or backslashes.
        let error = "use https://github.com/OWNER/REPO or a /releases/tag/VERSION link";
        let path = raw.strip_prefix(PREFIX).context(error)?;
        let mut segments = path.strip_suffix('/').unwrap_or(path).split('/');
        let owner = segments.next().context(error)?;
        let repo = segments.next().context(error)?;
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        ensure!(
            (1..=39).contains(&owner.len())
                && !owner.starts_with('-')
                && !owner.ends_with('-')
                && owner
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && (1..=100).contains(&repo.len())
                && !repo.ends_with('.')
                && !repo
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("git"))
                && repo
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            error
        );
        let tag = match segments.next() {
            None => None,
            Some("releases") if segments.next() == Some("tag") => {
                let tag = segments.next().context(error)?;
                ensure!(valid_tag(tag) && segments.next().is_none(), error);
                Some(tag.to_owned())
            }
            _ => bail!(error),
        };
        Ok(Self {
            slug: format!("{owner}/{repo}").to_ascii_lowercase(),
            tag,
        })
    }

    pub(super) fn repository(&self) -> String {
        format!("{PREFIX}{}", self.slug)
    }

    fn endpoint(&self) -> String {
        let selection = self
            .tag
            .as_ref()
            .map_or_else(|| "latest".to_owned(), |t| format!("tags/{t}"));
        format!(
            "https://api.github.com/repos/{}/releases/{selection}",
            self.slug
        )
    }

    pub(super) fn client() -> Result<Client> {
        Client::builder()
            .user_agent(concat!("ever-one/", env!("CARGO_PKG_VERSION")))
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(90))
            .build()
            .context("could not initialize release client")
    }

    pub(super) async fn public_key(&self, tag: &str) -> Result<String> {
        ensure!(valid_tag(tag), "invalid publisher tag");
        let url = format!(
            "https://raw.githubusercontent.com/{}/refs/tags/{tag}/publisher.pem",
            self.slug
        );
        let response = Self::client()?
            .get(url)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("could not reach the tagged publisher key"))?;
        ensure!(
            response.status() == StatusCode::OK,
            "no publisher.pem at this tag; use --publisher-key with an independent PEM"
        );
        let bytes = bounded(response, 4096).await?;
        String::from_utf8(bytes).context("invalid public key")
    }

    pub(super) async fn download(&self, require_asset_digest: bool) -> Result<(String, Vec<u8>)> {
        let client = Self::client()?;
        if !require_asset_digest {
            let tag = match &self.tag {
                Some(tag) => tag.clone(),
                None => self.latest(&client).await?,
            };
            let url = format!("{}/releases/download/{tag}/{ASSET}", self.repository());
            return Ok((tag, get(&client, &url, true, LIMIT).await?));
        }
        self.resolve(async |url: String, asset, max| get(&client, &url, asset, max).await)
            .await
    }

    // The documented public download route does not consume REST API quota. Accept the
    // version from a redirect only when it stays on this repository and names this asset.
    async fn latest(&self, client: &Client) -> Result<String> {
        let response = client
            .get(format!(
                "{}/releases/latest/download/{ASSET}",
                self.repository()
            ))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("could not reach GitHub releases"))?;
        ensure!(
            response.status() == StatusCode::FOUND,
            "no public release download; publish ever-app-release.json with 'ever one app pack' or review the source with 'ever one deploy --plan'"
        );
        self.redirect_tag(
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("missing release redirect")?,
        )
    }

    fn redirect_tag(&self, location: &str) -> Result<String> {
        let base = format!("{}/releases/download/", self.repository());
        let (prefix, rest) = location
            .split_at_checked(base.len())
            .context("invalid release redirect")?;
        ensure!(
            prefix.eq_ignore_ascii_case(&base),
            "release redirects outside the requested repository"
        );
        let tag = rest
            .strip_suffix(&format!("/{ASSET}"))
            .filter(|t| valid_tag(t))
            .context("unexpected release tag or attachment")?;
        Ok(tag.to_owned())
    }

    async fn resolve(
        &self,
        mut fetch: impl AsyncFnMut(String, bool, usize) -> Result<Vec<u8>>,
    ) -> Result<(String, Vec<u8>)> {
        let info = fetch(self.endpoint(), false, 2 * 1024 * 1024).await?;
        let (tag, asset) = select(&info, self.tag.as_deref())?;
        ensure!(asset.digest.is_some(), "no GitHub asset digest available");
        let url = format!(
            "https://api.github.com/repos/{}/releases/assets/{}",
            self.slug, asset.id
        );
        let bytes = fetch(url, true, asset.size).await?;
        asset.check(&bytes)?;
        Ok((tag, bytes))
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    id: u64,
    size: usize,
    digest: Option<String>,
}

impl Asset {
    fn check(&self, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() == self.size, "incomplete release attachment");
        if let Some(expected) = &self.digest {
            ensure!(
                *expected == format!("sha256:{}", hex::encode(Sha256::digest(bytes))),
                "attachment digest mismatch"
            );
        }
        Ok(())
    }
}

fn select(bytes: &[u8], wanted: Option<&str>) -> Result<(String, Asset)> {
    let release: Release =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid release metadata"))?;
    ensure!(
        !release.draft
            && valid_tag(&release.tag_name)
            && wanted.map_or(!release.prerelease, |t| t == release.tag_name),
        "release does not match the requested version"
    );
    let mut matching = release.assets.into_iter().filter(|a| a.name == ASSET);
    let asset = matching.next().context("missing ever-app-release.json; publish with 'ever one app pack' or review the source separately with 'ever one deploy --plan'")?;
    ensure!(
        matching.next().is_none()
            && asset.state == "uploaded"
            && asset.id > 0
            && (1..=LIMIT).contains(&asset.size),
        "ambiguous, incomplete or oversized release attachment"
    );
    Ok((release.tag_name, asset))
}

fn asset_location(value: &str) -> Result<Url> {
    let url = Url::parse(value).ok().context("invalid asset redirect")?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.fragment().is_none()
            && matches!(
                url.host_str(),
                Some(
                    "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                        | "github-releases.githubusercontent.com"
                )
            ),
        "untrusted release asset location"
    );
    Ok(url)
}

async fn get(client: &Client, url: &str, asset: bool, max: usize) -> Result<Vec<u8>> {
    let accept = if asset {
        "application/octet-stream"
    } else {
        "application/vnd.github+json"
    };
    let failed = || anyhow::anyhow!("release download failed; check connectivity and try again");
    let mut response = client
        .get(url)
        .header(header::ACCEPT, accept)
        .send()
        .await
        .map_err(|_| failed())?;
    if asset && response.status() == StatusCode::FOUND {
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .context("missing asset redirect")?;
        response = client
            .get(asset_location(location)?)
            .send()
            .await
            .map_err(|_| failed())?;
    }
    match response.status() {
        StatusCode::OK => (),
        StatusCode::NOT_FOUND => bail!(
            "public release unavailable; publish ever-app-release.json with 'ever one app pack' or inspect a trusted source with 'ever one deploy --plan'"
        ),
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            bail!("release request refused or rate limited; try again later or use --release-file")
        }
        other => bail!("unexpected release response (HTTP {})", other.as_u16()),
    }
    bounded(response, max).await
}

pub(super) async fn bounded(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let failed = || anyhow::anyhow!("release download failed");
    ensure!(
        response.content_length().is_none_or(|n| n <= max as u64),
        "oversized release response"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
        ensure!(
            chunk.len() <= max - bytes.len(),
            "oversized release response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn info() -> Value {
        json!({"tag_name":"v1.0.0", "draft":false, "prerelease":false, "assets":[
            {"id":789,"name":ASSET,"size":3,"state":"uploaded",
            "digest":format!("sha256:{}", hex::encode(Sha256::digest(b"abc"))),
            "browser_download_url":"https://ignored.invalid/never"},
            {"id":987,"name":"other","size":20,"state":"uploaded"}
        ]})
    }

    #[tokio::test]
    async fn downloads_only_the_public_release_and_its_numbered_asset() {
        for (suffix, selector) in [("", "latest"), ("/releases/tag/v1.0.0", "tags/v1.0.0")] {
            let source =
                Source::parse(&format!("https://github.com/acme/unlisted{suffix}")).unwrap();
            let mut requests = Vec::new();
            let (tag, result) = source
                .resolve(async |url, asset, limit| {
                    requests.push((url, limit));
                    if asset {
                        Ok(b"abc".to_vec())
                    } else {
                        Ok(serde_json::to_vec(&info())?)
                    }
                })
                .await
                .unwrap();
            assert_eq!(tag, "v1.0.0");
            assert_eq!(result, b"abc");
            assert_eq!(
                requests,
                [
                    (
                        format!("https://api.github.com/repos/acme/unlisted/releases/{selector}"),
                        2 * 1024 * 1024
                    ),
                    (
                        "https://api.github.com/repos/acme/unlisted/releases/assets/789".to_owned(),
                        3
                    ),
                ]
            );
        }
    }

    #[test]
    fn refuses_ambiguous_moved_and_damaged_releases() {
        let metadata = info();
        let data = serde_json::to_vec(&metadata).unwrap();
        let (_, asset) = select(&data, None).unwrap();
        assert!(asset.check(b"ab").is_err());
        assert!(asset.check(b"abd").is_err());
        assert!(select(&data, Some("v2.0.0")).is_err());
        for (pointer, value) in [
            ("/draft", json!(true)),
            ("/prerelease", json!(true)),
            ("/assets", json!([])),
            ("/assets/0/state", json!("open")),
            ("/assets/0/size", json!(LIMIT + 1)),
            ("/assets/1", metadata["assets"][0].clone()),
        ] {
            let mut changed = metadata.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(
                select(&serde_json::to_vec(&changed).unwrap(), None).is_err(),
                "{pointer}"
            );
        }
        let mut pre = metadata;
        pre["prerelease"] = json!(true);
        assert!(select(&serde_json::to_vec(&pre).unwrap(), Some("v1.0.0")).is_ok());
    }

    #[test]
    fn latest_redirect_must_stay_on_the_requested_repository_and_asset() {
        let source = Source::parse("https://github.com/acme/unlisted").unwrap();
        let correct = format!("https://github.com/Acme/Unlisted/releases/download/v1.0.0/{ASSET}");
        assert_eq!(source.redirect_tag(&correct).unwrap(), "v1.0.0");
        for bad in [
            correct.replace("Acme", "Other"),
            correct.replace("github.com", "example.com"),
            correct.replace(ASSET, "file.zip"),
            correct.replace("v1.0.0", "v1.0.0/../v2.0.0"),
            correct.replace("v1.0.0", "v%2F2"),
            format!("{correct}?query"),
        ] {
            assert!(source.redirect_tag(&bad).is_err());
        }
    }

    #[test]
    fn follows_only_https_release_storage() {
        assert!(
            asset_location("https://release-assets.githubusercontent.com/download?sig=example")
                .is_ok()
        );
        for url in [
            "http://release-assets.githubusercontent.com/download",
            "https://127.0.0.1/",
            "https://release-assets.githubusercontent.com.evil.invalid/download",
            "file:///tmp/download",
            "https://user@release-assets.githubusercontent.com/",
            "https://release-assets.githubusercontent.com:8888/",
        ] {
            assert!(asset_location(url).is_err());
        }
    }
}
