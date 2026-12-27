//! A cloud machine's own metadata (spec 025 / H04): the provider, region, zone, machine type and
//! instance id from the provider's metadata address, for the node's `ever.*` labels and for One to
//! check that a server is the machine it was adopted as.
//!
//! - Read once per agent process, when the facts are first asked for.
//! - At most [`LIMIT`] per address: an address that does not answer in time is not asked again
//!   (the link-local `169.254.169.254` serves several providers), so a machine without a cloud
//!   pays at most one wait per address.
//! - Never inside a container (the container packaging, or `/.dockerenv`, `/run/.containerenv`):
//!   the address is the host's, often unreachable from a container, and the wait would be wasted.
//! - The provider the machine's DMI names is asked first, alone when it is a known one.

use std::sync::Arc;
use std::time::Duration;

use ever_one_node_proto::facts::Cloud;
use serde_json::Value;

/// How long one address may take.
pub const LIMIT: Duration = Duration::from_millis(150);

/// The providers asked, in order, when the machine names none.
pub const PROVIDERS: &[&str] = &["aws", "azure", "digitalocean", "hetzner", "gcp"];

/// Where the metadata lives, and whether to ask.
#[derive(Debug, Clone)]
pub struct Metadata {
    /// The link-local address (`http://169.254.169.254`).
    pub base: String,
    /// Google's (`http://metadata.google.internal`).
    pub google: String,
    /// How long one address may take.
    pub limit: Duration,
    /// Whether to ask at all (not inside a container).
    pub enabled: bool,
    read: Arc<tokio::sync::OnceCell<Option<Cloud>>>,
}

impl Metadata {
    /// The usual addresses, asked unless the agent runs in a container.
    #[must_use]
    pub fn standard(in_container: bool) -> Self {
        Self {
            base: "http://169.254.169.254".into(),
            google: "http://metadata.google.internal".into(),
            limit: LIMIT,
            enabled: !in_container,
            read: Arc::default(),
        }
    }

    /// Both addresses at `base` (a stand-in), asked.
    #[must_use]
    pub fn at(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            google: base.trim_end_matches('/').to_owned(),
            limit: LIMIT,
            enabled: true,
            read: Arc::default(),
        }
    }

    /// Whether this process runs in a container, as far as it can tell.
    #[must_use]
    pub fn in_container(host_root: &std::path::Path) -> bool {
        host_root != std::path::Path::new("/")
            || std::path::Path::new("/.dockerenv").exists()
            || std::path::Path::new("/run/.containerenv").exists()
    }

    /// What the machine's metadata says, `hint` (its DMI's provider) first; read once.
    pub async fn cloud(&self, hint: Option<&str>) -> Option<Cloud> {
        if !self.enabled {
            return None;
        }
        self.read
            .get_or_init(|| async { self.read_now(hint).await })
            .await
            .clone()
    }

    async fn read_now(&self, hint: Option<&str>) -> Option<Cloud> {
        let client = reqwest::Client::builder()
            .timeout(self.limit)
            .connect_timeout(self.limit)
            .no_proxy()
            .build()
            .ok()?;
        let order: Vec<&str> = match hint {
            Some(h) if PROVIDERS.contains(&h) => vec![h],
            _ => PROVIDERS.to_vec(),
        };
        let mut silent: Vec<String> = Vec::new();
        for provider in order {
            let address = if provider == "gcp" {
                &self.google
            } else {
                &self.base
            };
            if silent.contains(address) {
                continue;
            }
            match self.ask(&client, provider).await {
                Asked::Found(cloud) => return Some(cloud),
                Asked::Silent => silent.push(address.clone()),
                Asked::No => {}
            }
        }
        None
    }

    async fn ask(&self, client: &reqwest::Client, provider: &str) -> Asked {
        let got = match provider {
            "aws" => self.aws(client).await,
            "gcp" => self.gcp(client).await,
            "azure" => self.azure(client).await,
            "digitalocean" => self.digitalocean(client).await,
            "hetzner" => self.hetzner(client).await,
            _ => return Asked::No,
        };
        match got {
            Ok(Some(cloud)) => Asked::Found(cloud),
            Err(e) if e.is_timeout() || e.is_connect() => Asked::Silent,
            Ok(None) | Err(_) => Asked::No,
        }
    }

    async fn aws(&self, client: &reqwest::Client) -> Result<Option<Cloud>, reqwest::Error> {
        let token = client
            .put(format!("{}/latest/api/token", self.base))
            .header("X-aws-ec2-metadata-token-ttl-seconds", "60")
            .send()
            .await?;
        if !token.status().is_success() {
            return Ok(None);
        }
        let token = token.text().await?;
        let doc = client
            .get(format!(
                "{}/latest/dynamic/instance-identity/document",
                self.base
            ))
            .header("X-aws-ec2-metadata-token", token.trim())
            .send()
            .await?;
        Ok(json_of(doc).await.map(|d| Cloud {
            provider: "aws".into(),
            region: text(&d, "region"),
            zone: text(&d, "availabilityZone"),
            instance_type: text(&d, "instanceType"),
            instance_id: text(&d, "instanceId"),
        }))
    }

    async fn gcp(&self, client: &reqwest::Client) -> Result<Option<Cloud>, reqwest::Error> {
        let doc = client
            .get(format!(
                "{}/computeMetadata/v1/instance/?recursive=true",
                self.google
            ))
            .header("Metadata-Flavor", "Google")
            .send()
            .await?;
        Ok(json_of(doc).await.map(|d| {
            let last =
                |key: &str| text(&d, key).map(|v| v.rsplit('/').next().unwrap_or(&v).to_owned());
            let zone = last("zone");
            Cloud {
                provider: "gcp".into(),
                region: zone
                    .as_deref()
                    .and_then(|z| z.rsplit_once('-'))
                    .map(|(r, _)| r.to_owned()),
                zone,
                instance_type: last("machineType"),
                instance_id: text(&d, "id"),
            }
        }))
    }

    async fn azure(&self, client: &reqwest::Client) -> Result<Option<Cloud>, reqwest::Error> {
        let doc = client
            .get(format!(
                "{}/metadata/instance/compute?api-version=2021-02-01",
                self.base
            ))
            .header("Metadata", "true")
            .send()
            .await?;
        Ok(json_of(doc).await.map(|d| Cloud {
            provider: "azure".into(),
            region: text(&d, "location"),
            zone: text(&d, "zone"),
            instance_type: text(&d, "vmSize"),
            instance_id: text(&d, "vmId"),
        }))
    }

    async fn digitalocean(
        &self,
        client: &reqwest::Client,
    ) -> Result<Option<Cloud>, reqwest::Error> {
        let doc = client
            .get(format!("{}/metadata/v1.json", self.base))
            .send()
            .await?;
        Ok(json_of(doc).await.and_then(|d| {
            d.get("droplet_id").map(|_| Cloud {
                provider: "digitalocean".into(),
                region: text(&d, "region"),
                zone: None,
                instance_type: None,
                instance_id: text(&d, "droplet_id"),
            })
        }))
    }

    async fn hetzner(&self, client: &reqwest::Client) -> Result<Option<Cloud>, reqwest::Error> {
        let doc = client
            .get(format!("{}/hetzner/v1/metadata", self.base))
            .send()
            .await?;
        if !doc.status().is_success() {
            return Ok(None);
        }
        let body = doc.text().await?;
        let field = |key: &str| {
            body.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                (k.trim() == key).then(|| v.trim().trim_matches('"').to_owned())
            })
        };
        Ok(field("instance-id").map(|id| Cloud {
            provider: "hetzner".into(),
            region: field("region"),
            zone: field("availability-zone"),
            instance_type: None,
            instance_id: Some(id),
        }))
    }
}

enum Asked {
    Found(Cloud),
    /// The address did not answer in time: not asked again.
    Silent,
    /// It answered, but not as this provider.
    No,
}

/// A JSON object answered with success, else `None`.
async fn json_of(response: reqwest::Response) -> Option<Value> {
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok().filter(Value::is_object)
}

/// A string or number field, as text, when it is not empty.
fn text(doc: &Value, key: &str) -> Option<String> {
    match doc.get(key)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::Metadata;

    /// The limit the tests give a stand-in that answers at once: far above the product's
    /// [`super::LIMIT`], so a loaded machine slows a test down without failing it. A client that
    /// asks wrongly still gets nothing (a 400 or a 404), whatever the limit.
    const PATIENT: Duration = Duration::from_secs(5);

    /// The stand-in's token: mixed case, so a client that changes its case is caught.
    const TOKEN: &str = "Tok-AbC123";

    /// The value of the header `name` (any case) of a raw request.
    fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.split("\r\n").skip(1).find_map(|line| {
            let (have, value) = line.split_once(':')?;
            have.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    /// Both addresses at `base`, asked with `limit` per address.
    fn at(base: &str, limit: Duration) -> Metadata {
        Metadata {
            limit,
            ..Metadata::at(base)
        }
    }

    /// A metadata stand-in: answers AWS's two requests (and nothing else, 404), counting them, as
    /// `IMDSv2` does: the token only to a `PUT` that says its lifetime in AWS's header (else 400),
    /// the document only to a request that carries the token in AWS's header, by name, with its
    /// case.
    async fn aws_standin(hits: Arc<AtomicUsize>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = request.lines().next().unwrap_or_default().to_owned();
                    let (status, body) = if first.starts_with("PUT /latest/api/token") {
                        let ttl = header(&request, "x-aws-ec2-metadata-token-ttl-seconds")
                            .and_then(|ttl| ttl.parse::<u32>().ok());
                        if ttl.is_some_and(|ttl| (1..=21_600).contains(&ttl)) {
                            ("200 OK", TOKEN.to_owned())
                        } else {
                            ("400 Bad Request", String::new())
                        }
                    } else if first.starts_with("GET /latest/dynamic/instance-identity/document")
                        && header(&request, "x-aws-ec2-metadata-token") == Some(TOKEN)
                    {
                        (
                            "200 OK",
                            r#"{"region":"eu-central-1","availabilityZone":"eu-central-1b","instanceType":"t3.medium","instanceId":"i-0abc"}"#.to_owned(),
                        )
                    } else {
                        ("404 Not Found", String::new())
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("http://{address}")
    }

    /// The product asks each address for 150 ms at most. The tests below give their stand-ins a
    /// longer limit, so this pins the product's own.
    #[test]
    fn the_product_gives_each_address_150_ms_at_most() {
        assert_eq!(Metadata::standard(false).limit, super::LIMIT);
        assert_eq!(Metadata::at("http://127.0.0.1:1").limit, super::LIMIT);
        assert!(super::LIMIT <= Duration::from_millis(150));
    }

    /// Against a metadata stand-in, the node reads its provider, region, zone, machine type and
    /// instance id, once.
    #[tokio::test]
    async fn a_cloud_machine_reads_its_metadata_once() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base = aws_standin(hits.clone()).await;
        let metadata = at(&base, PATIENT);
        let cloud = metadata.cloud(Some("aws")).await.unwrap();
        assert_eq!(cloud.provider, "aws");
        assert_eq!(cloud.region.as_deref(), Some("eu-central-1"));
        assert_eq!(cloud.zone.as_deref(), Some("eu-central-1b"));
        assert_eq!(cloud.instance_type.as_deref(), Some("t3.medium"));
        assert_eq!(cloud.instance_id.as_deref(), Some("i-0abc"));
        let asked = hits.load(Ordering::SeqCst);
        assert_eq!(metadata.cloud(Some("aws")).await, Some(cloud));
        assert_eq!(hits.load(Ordering::SeqCst), asked, "read once");
        // Without a hint the providers are tried in order until one answers.
        assert_eq!(
            at(&base, PATIENT).cloud(None).await.map(|c| c.provider),
            Some("aws".to_owned())
        );
    }

    /// Inside a container no metadata address is called; an address that never answers is asked
    /// once and costs its limit (the link-local address serves four providers, and `at` puts
    /// Google's there too). The connections it accepted say how often it was asked, so the limit
    /// can be longer than the product's 150 ms: one wait on a loaded machine is not taken for five.
    #[tokio::test]
    async fn no_call_in_a_container_and_a_silent_address_costs_its_limit() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base = aws_standin(hits.clone()).await;
        let mut boxed = Metadata::at(&base);
        boxed.enabled = false;
        assert_eq!(boxed.cloud(None).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was called");

        // Accepts, counts and never answers.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = silent.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let held = tokio::spawn({
            let accepted = accepted.clone();
            async move {
                let mut kept = Vec::new();
                while let Ok((socket, _)) = silent.accept().await {
                    accepted.fetch_add(1, Ordering::SeqCst);
                    kept.push(socket);
                }
            }
        });
        // The fastest of three counts: a machine that stood still once did not wait four times.
        let limit = Duration::from_secs(1);
        let mut fastest = Duration::MAX;
        for asked in 1..=3 {
            let started = Instant::now();
            assert_eq!(
                at(&format!("http://{address}"), limit).cloud(None).await,
                None
            );
            let took = started.elapsed();
            assert_eq!(
                accepted.load(Ordering::SeqCst),
                asked,
                "one address, asked once: {took:?}"
            );
            assert!(took >= limit, "it waited for the address: {took:?}");
            fastest = fastest.min(took);
            if fastest < limit * 4 {
                break;
            }
        }
        assert!(
            fastest < limit * 4,
            "one wait, not one per provider: {fastest:?}"
        );
        held.abort();
    }
}
