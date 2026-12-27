//! `ever-one-outbound` — outbound HTTP for plugins, limited to the hosts they declare (rule R14,
//! security walkthrough V1).
//!
//! A plugin's manifest names the hosts it talks to (`outbound_hosts`). [`builder`] gives it a
//! `reqwest` client whose DNS resolution refuses every other name, so a mistake (or an injected
//! URL) cannot reach anything else. The endpoints the operator configures (a self-hosted GitLab, a
//! test server) are allowed too. A manifest that lists `*` (plugins whose endpoints are the
//! operator's or the team's own: SMTP, `OpenBao`, S3, webhooks with their own SSRF guard) gets an
//! unrestricted client.
//!
//! Patterns are exact host names or `*.example.com` (any subdomain, not the apex).
//!
//! - **Redirects** are checked hop by hop against the same list, IP literals included, so an
//!   allowed upstream cannot bounce a request to a metadata address or anywhere else.
//! - **The first URL** of a request is built by the plugin from its code and the operator's
//!   configuration. A host name in it is checked at resolution; an IP literal skips resolution
//!   (in-cluster Kubernetes is addressed that way). [`AllowList::allows_url`] checks one directly.
//! - **Response bodies** can be read with a size cap ([`body::read_capped`],
//!   [`body::json_capped`], [`body::DEFAULT_BODY_CAP`]): callers opt in.
//! - **A system proxy** (`HTTP(S)_PROXY`, `ALL_PROXY`) stays the operator's choice: its host is
//!   admitted, and since the proxy then sees the target, not this resolver, a warning says that the
//!   proxy's own rules apply.

pub mod body;
pub mod probe;
pub mod public;

pub use body::{BodyError, DEFAULT_BODY_CAP, json_capped, read_capped};

use std::net::SocketAddr;
use std::sync::Arc;

use ever_one_plugin_api::PluginManifest;

/// The hosts one plugin may reach.
#[derive(Debug, Clone)]
pub struct AllowList {
    plugin: String,
    any: bool,
    patterns: Vec<String>,
}

impl AllowList {
    /// The manifest's hosts plus the hosts of the configured `endpoints` (URLs or bare hosts).
    #[must_use]
    pub fn new<S: AsRef<str>>(
        manifest: &PluginManifest,
        endpoints: impl IntoIterator<Item = S>,
    ) -> Self {
        let mut patterns: Vec<String> = manifest
            .outbound_hosts
            .iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        for e in endpoints {
            if let Some(host) = host_of(e.as_ref()) {
                patterns.push(host);
            }
        }
        Self {
            plugin: manifest.id.to_string(),
            any: patterns.iter().any(|p| p == "*"),
            patterns,
        }
    }

    /// Whether `host` (a DNS name or an IP literal) is allowed.
    #[must_use]
    pub fn allows(&self, host: &str) -> bool {
        if self.any {
            return true;
        }
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.patterns.iter().any(|p| match p.strip_prefix("*.") {
            Some(apex) => host.len() > apex.len() + 1 && host.ends_with(&format!(".{apex}")),
            None => *p == host,
        })
    }

    /// Whether a URL's host is allowed (for IP-literal URLs, which skip name resolution).
    #[must_use]
    pub fn allows_url(&self, url: &str) -> bool {
        host_of(url).is_some_and(|h| self.allows(&h))
    }

    /// Whether the list allows any host at all (`*`).
    #[must_use]
    pub fn is_unrestricted(&self) -> bool {
        self.any
    }
}

/// The host of a URL, or of a bare `host[:port]`.
fn host_of(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // `gitlab.acme.test:8443` parses as a URL with scheme `gitlab.acme.test` and no host: such a
    // bare `host:port` is read as `https://host:port`.
    let host = |u: &url::Url| {
        u.host_str()
            .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
    };
    url::Url::parse(s).ok().and_then(|u| host(&u)).or_else(|| {
        url::Url::parse(&format!("https://{s}"))
            .ok()
            .and_then(|u| host(&u))
    })
}

/// The hosts of the proxies the environment configures (reqwest uses them by default).
fn system_proxies() -> Vec<String> {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok())
    .filter_map(|v| host_of(&v))
    .collect()
}

/// Resolves only allowed names.
struct Guarded(Arc<AllowList>);

impl reqwest::dns::Resolve for Guarded {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let list = Arc::clone(&self.0);
        let host = name.as_str().to_owned();
        Box::pin(async move {
            if !list.allows(&host) {
                return Err(format!(
                    "the {} plugin may not reach {host}: it is not in the plugin's outbound_hosts",
                    list.plugin
                )
                .into());
            }
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A `reqwest` client builder for `manifest`'s plugin that can reach only its declared hosts and
/// the configured `endpoints`. Callers add their own timeouts and headers.
pub fn builder<S: AsRef<str>>(
    manifest: &PluginManifest,
    endpoints: impl IntoIterator<Item = S>,
) -> reqwest::ClientBuilder {
    let mut list = AllowList::new(manifest, endpoints);
    let base = reqwest::Client::builder();
    if list.is_unrestricted() {
        return base;
    }
    let proxies = system_proxies();
    if !proxies.is_empty() {
        tracing::warn!(
            plugin = %list.plugin,
            proxies = ?proxies,
            "outbound: a system proxy is configured; the proxy sees the target hosts, so its own \
             rules decide what this plugin can reach beyond its outbound_hosts"
        );
        list.patterns.extend(proxies);
    }
    let list = Arc::new(list);
    let hops = Arc::clone(&list);
    base.dns_resolver(Arc::new(Guarded(list)))
        // Every redirect hop is checked too, IP literals included.
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if hops.allows_url(attempt.url().as_str()) {
                attempt.follow()
            } else {
                let to = attempt.url().host_str().unwrap_or_default().to_owned();
                attempt.error(format!(
                    "the {} plugin may not be redirected to {to}: it is not in the plugin's \
                     outbound_hosts",
                    hops.plugin
                ))
            }
        }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap IS the test failing")]
mod tests {
    use super::{AllowList, builder};
    use ever_one_plugin_api::{PluginId, PluginManifest};

    const MANIFEST: PluginManifest = PluginManifest {
        id: PluginId::new("demo"),
        name: "Demo",
        version: "0.0.0",
        description: "",
        capabilities: &[],
        permissions: &[],
        outbound_hosts: &["api.example.com", "*.cdn.example.com"],
        env: &[],
        storage: &[],
    };

    #[test]
    fn declared_and_configured_hosts_only() {
        let list = AllowList::new(&MANIFEST, ["http://127.0.0.1:9999/v1", "gitlab.acme.test"]);
        assert!(list.allows("api.example.com"));
        assert!(list.allows("API.example.com."), "case and the root dot");
        assert!(list.allows("eu.cdn.example.com"));
        assert!(
            !list.allows("cdn.example.com"),
            "a wildcard is subdomains only"
        );
        assert!(!list.allows("evil.example.com"));
        assert!(!list.allows("api.example.com.evil.test"));
        assert!(list.allows("127.0.0.1"), "a configured endpoint");
        assert!(list.allows("gitlab.acme.test"));
        assert!(list.allows_url("https://api.example.com/x"));
        assert!(!list.allows_url("http://10.0.0.1/"), "IP literals too");
    }

    #[tokio::test]
    async fn the_client_refuses_an_undeclared_host() {
        let client = builder(&MANIFEST, std::iter::empty::<&str>())
            .build()
            .unwrap();
        let error = client
            .get("http://not-declared.invalid/")
            .send()
            .await
            .unwrap_err();
        let chain = format!("{error:?}");
        assert!(chain.contains("outbound_hosts"), "{chain}");
    }

    #[test]
    fn a_bare_host_and_port_counts() {
        let list = AllowList::new(&MANIFEST, ["gitlab.acme.test:8443"]);
        assert!(list.allows("gitlab.acme.test"));
    }

    #[tokio::test]
    async fn a_redirect_off_the_list_is_refused() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/\r\n\
                          Content-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });
        let client = builder(&MANIFEST, [format!("http://127.0.0.1:{port}")])
            .build()
            .unwrap();
        let error = client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains("redirected"), "{error:?}");
    }

    #[test]
    fn a_star_is_unrestricted() {
        const OPEN: PluginManifest = PluginManifest {
            id: PluginId::new("open"),
            name: "Open",
            version: "0.0.0",
            description: "",
            capabilities: &[],
            permissions: &[],
            outbound_hosts: &["*"],
            env: &[],
            storage: &[],
        };
        assert!(AllowList::new(&OPEN, std::iter::empty::<&str>()).allows("anything.test"));
    }
}
