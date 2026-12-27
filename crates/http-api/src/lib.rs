//! `ever-one-http-api` — how a plugin contributes HTTP routes and real-time topics.
//!
//! Kept out of `ever-one-plugin-api` on purpose: that contract stays free of I/O crates so a
//! plugin's logic can be tested with no runtime. A plugin that serves HTTP also implements
//! [`HttpSurface`] from this crate; the composition root mounts each surface's router under the
//! plugin's own prefix (`/v1/{id}`), merges its `OpenAPI` fragment, and registers its topic rules.
//!
//! The crate also carries the request vocabulary every plugin shares, so error bodies and the
//! "who is asking" question are answered identically everywhere:
//!
//! - [`ApiError`] — RFC 9457 `application/problem+json`, built from [`ever_one_core::OneError`];
//! - [`CurrentPrincipal`] / [`SignedIn`] — extractors over the principal the root's auth layer
//!   resolved and put into the request extensions.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod client;
mod error;
mod principal;
mod resolver;
mod topics;

pub use client::{ClientAddressRule, ClientIp, client_ip};
pub use error::{ApiError, ApiResult};
pub use principal::{CurrentPrincipal, SignedIn};
pub use resolver::{Anonymous, PrincipalResolver};
pub use topics::{TopicAccess, TopicRule};

use ever_one_plugin_api::{PluginError, PluginId, PluginResult, Resources};

/// The log target of security events (ASVS 7.1, security walkthrough item 23): sign-ins and
/// failed sign-ins, throttling, sign-outs, and refused access. Operators route it on its own
/// (`RUST_LOG=ever_one::security=info`). An event never carries a token, an email or a full
/// path; it names an account id and an address at most.
pub const SECURITY_LOG: &str = "ever_one::security";

/// The origin users reach the app on (`ONE_PUBLIC_URL`), for plugins that build links — sign-in
/// mail, invitation links, OAuth redirect URIs. Provided through the plugin resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl(pub String);

impl PublicUrl {
    /// Joins a path onto the origin.
    #[must_use]
    pub fn join(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.0.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// Whether the origin names this machine: `localhost` or a `.localhost` name, a loopback IPv4
    /// address or `[::1]`, over `http` or `https`, with no user name or password in front of the
    /// host. A `.localhost` name is this machine by RFC 6761. It is the one rule: the server's own
    /// check of `ONE_PUBLIC_URL` asks it, and so does every plugin that decides from it whether the
    /// installation is this machine, except `ever-auth`, which keeps spec 009's stricter transport
    /// rule. `ever-one loadtest` asks it, so it runs only where the fakes it switches on start.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        let Ok(url) = url::Url::parse(&self.0) else {
            return false;
        };
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return false;
        }
        // The parser has lowercased a name, and written a decimal or hex IPv4 host as an address.
        match url.host() {
            Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
    }

    /// The public URL as an error or a log line shows it: its scheme, host and port. A user name or
    /// password written in front of the host is never shown, only that one is there
    /// (`http://admin:s3cret@localhost:8970` is `http://localhost:8970 (a user name or password,
    /// not shown)`). The path is left out, an empty value is `not set`, and a value with no host is
    /// not shown at all. The URLs that carry a user name are exactly the ones [`Self::is_loopback`]
    /// refuses, so the texts that say why name them.
    #[must_use]
    pub fn shown(&self) -> String {
        if self.0.is_empty() {
            return "not set".to_owned();
        }
        let Ok(url) = url::Url::parse(&self.0) else {
            return "(not a URL)".to_owned();
        };
        let Some(host) = url.host_str() else {
            return "(not a URL with a host)".to_owned();
        };
        let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
        let userinfo = if url.username().is_empty() && url.password().is_none() {
            ""
        } else {
            " (a user name or password, not shown)"
        };
        format!("{}://{host}{port}{userinfo}", url.scheme())
    }

    /// The first step of a fake's `init` once it is switched on. It is `Ok` when the installation's
    /// public URL names this machine ([`Self::is_loopback`]). Otherwise it is the refusal, before
    /// the fake installs anything. A fake answers with fixtures and does what its tests script, so
    /// a switch left on (its `"enabled": true`, or `switch`) on a real installation stops the boot
    /// instead of standing in for a real provider.
    ///
    /// # Errors
    /// A configuration error naming the plugin, the public URL and `switch`, when the public URL
    /// is missing or does not name this machine.
    pub fn loopback_only(
        resources: &Resources,
        plugin: PluginId,
        switch: &str,
    ) -> PluginResult<()> {
        let url = resources.get::<Self>();
        if url.as_ref().is_some_and(Self::is_loopback) {
            return Ok(());
        }
        let url = url.map_or_else(|| "not set".to_owned(), |url| url.shown());
        Err(PluginError::config(
            plugin,
            format!(
                "it is a fake, for tests and local development, so it serves loopback \
                 installations only (the public URL is {url}); switch it off: set its \
                 \"enabled\" setting to false and unset {switch}"
            ),
        ))
    }
}

/// A plugin's HTTP surface.
pub trait HttpSurface: Send + Sync {
    /// Which plugin this surface belongs to; its routes mount under `/v1/{id}`.
    fn plugin(&self) -> PluginId;

    /// The routes, relative to `/v1/{id}`, with the plugin's own state already applied.
    fn router(&self) -> axum::Router;

    /// Routes mounted at the site root instead of under the plugin prefix — inbound webhook paths
    /// that third parties already have configured (e.g. `/api/webhooks/stripe`, rule R140). Empty
    /// by default; every entry is listed by `ever-one plugins` so none is hidden.
    fn root_router(&self) -> Option<axum::Router> {
        None
    }

    /// Routes of an internal **platform API** (spec 014): served only on the platform listener
    /// (`ONE_PLATFORM_BIND`, mTLS with a caller certificate), merged at that listener's root
    /// (`/v1/…` for the Provisioner API, `/control/v1/…` for the Inference API), never on the
    /// public listener. Each request carries the caller's `CallerIdentity` in its extensions.
    /// `None` by default.
    fn platform_router(&self) -> Option<axum::Router> {
        None
    }

    /// Routes **agent instances** call (spec 017): served only on the instance listener
    /// (`ONE_INFERENCE_BIND`, mTLS with an instance certificate from the Instance CA), merged at
    /// that listener's root (`/v1/messages`, `/v1/chat/completions`, …), never on the public or the
    /// platform listener. Each request carries the instance's `InstanceIdentity` in its extensions.
    /// Mounted only for plugins that declare `Capability::PlatformApi`. `None` by default.
    fn instance_router(&self) -> Option<axum::Router> {
        None
    }

    /// The real-time topic namespaces this plugin publishes, and who may subscribe to them.
    fn topics(&self) -> &'static [TopicRule] {
        &[]
    }

    /// For each event type this plugin emits, the payload fields subscribers may see (dotted
    /// paths). An event type not listed here crosses to subscribers with an empty payload.
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[]
    }

    /// Event types that carry *current state* (gauges) and may be coalesced to their latest value.
    fn gauges(&self) -> &'static [&'static str] {
        &[]
    }

    /// The `OpenAPI` fragment describing [`HttpSurface::router`], merged into `/v1/openapi.json`.
    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        None
    }
}

/// A shared plugin serves its surface through the `Arc` the root holds.
impl<T: HttpSurface + ?Sized> HttpSurface for std::sync::Arc<T> {
    fn plugin(&self) -> PluginId {
        (**self).plugin()
    }

    fn router(&self) -> axum::Router {
        (**self).router()
    }

    fn root_router(&self) -> Option<axum::Router> {
        (**self).root_router()
    }

    fn platform_router(&self) -> Option<axum::Router> {
        (**self).platform_router()
    }

    fn instance_router(&self) -> Option<axum::Router> {
        (**self).instance_router()
    }

    fn topics(&self) -> &'static [TopicRule] {
        (**self).topics()
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        (**self).event_fields()
    }

    fn gauges(&self) -> &'static [&'static str] {
        (**self).gauges()
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        (**self).openapi()
    }
}

#[cfg(test)]
mod tests {
    use ever_one_plugin_api::{PluginId, Resources};

    use super::PublicUrl;

    /// The rule of the fakes' own copies, with `.localhost` names. `localhost` and a `.localhost`
    /// name in any case, any loopback IPv4 address (in decimal or hex too, which the parser writes
    /// as one) and `[::1]`, over `http` or `https`, are this machine. A user name or password in
    /// front of the host, another scheme, a name that only starts with `localhost` or a loopback
    /// address, a name with a trailing dot, an IPv4-mapped IPv6 address, an unspecified address and
    /// a string that is no URL are not. The cases the parser decides are pinned here.
    #[test]
    fn only_a_loopback_public_url_is_this_machine() {
        for url in [
            "http://localhost:8970",
            "https://LOCALHOST",
            "http://one.localhost:8970",
            "https://One.LocalHost",
            "http://127.0.0.1:3000",
            "http://127.8.0.1",
            "http://2130706433",
            "http://0x7f.0.0.1",
            "http://[::1]:80",
        ] {
            assert!(PublicUrl(url.into()).is_loopback(), "{url}");
        }
        for url in [
            "https://one-app.ever.co",
            "http://127.0.0.1@one-app.ever.co",
            "http://user@localhost",
            "http://user:secret@localhost",
            "http://localhost.one.ever.co",
            "http://127.0.0.1.attacker.com",
            "http://localhost.attacker.com",
            "http://localhost.",
            "http://one.localhost.",
            "ftp://localhost",
            "http://[::ffff:127.0.0.1]",
            "http://0.0.0.0",
            "http://[::]",
            "not a url",
            "",
        ] {
            assert!(!PublicUrl(url.into()).is_loopback(), "{url}");
        }
    }

    /// `loopback_only` lets a fake start on a loopback public URL, and refuses it on another one or
    /// with none, naming the plugin, the URL and the switch.
    #[test]
    fn a_fake_starts_on_loopback_installations_only() {
        let plugin = PluginId::new("unit-fake");
        let local = Resources::new().with(PublicUrl("http://localhost:8970".into()));
        assert!(PublicUrl::loopback_only(&local, plugin, "ONE_UNIT_FAKE").is_ok());
        let public = Resources::new().with(PublicUrl("https://one.example.com".into()));
        for (resources, shown) in [
            (public, "https://one.example.com"),
            (Resources::new(), "not set"),
        ] {
            let refused = PublicUrl::loopback_only(&resources, plugin, "ONE_UNIT_FAKE")
                .unwrap_err()
                .to_string();
            for part in [
                "unit-fake",
                "loopback installations only",
                shown,
                "ONE_UNIT_FAKE",
            ] {
                assert!(refused.contains(part), "{part}: {refused}");
            }
        }
    }

    /// A URL is shown by its scheme, host and port, never with the user name or password written in
    /// front of the host.
    #[test]
    fn a_public_url_is_shown_without_its_user_name_or_password() {
        for (url, shown) in [
            ("https://one.example.com", "https://one.example.com"),
            ("http://localhost:8970/one/", "http://localhost:8970"),
            (
                "http://admin:s3cret@localhost:8970",
                "http://localhost:8970 (a user name or password, not shown)",
            ),
            (
                "http://localhost:80@evil.example.com",
                "http://evil.example.com (a user name or password, not shown)",
            ),
            (
                "https://:s3cret@one.example.com",
                "https://one.example.com (a user name or password, not shown)",
            ),
            ("admin:s3cret@localhost:8970", "(not a URL with a host)"),
            ("not a url", "(not a URL)"),
            ("", "not set"),
        ] {
            assert_eq!(PublicUrl(url.into()).shown(), shown, "{url}");
        }
    }

    /// A fake's refusal names the public URL without its user name or password.
    #[test]
    fn a_fakes_refusal_never_shows_the_public_urls_user_name_or_password() {
        let plugin = PluginId::new("unit-fake");
        let resources =
            Resources::new().with(PublicUrl("http://admin:s3cret@localhost:8970".into()));
        let refused = PublicUrl::loopback_only(&resources, plugin, "ONE_UNIT_FAKE")
            .unwrap_err()
            .to_string();
        for secret in ["admin", "s3cret"] {
            assert!(!refused.contains(secret), "{secret}: {refused}");
        }
        assert!(refused.contains("http://localhost:8970"), "{refused}");
    }
}
