//! Names of images: [`Reference`] (`registry/repository[:tag][@digest]`), [`Digest`] and
//! [`Platform`], parsed and normalised the way OCI registries and container engines read them
//! (a name without a registry is on Docker Hub, a one-part Docker Hub name is under `library/`).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

/// The registry a name without one points at.
pub const DOCKER_HUB: &str = "docker.io";

/// Why a name did not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NameError(pub String);

fn bad(what: impl fmt::Display) -> NameError {
    NameError(what.to_string())
}

// ── digests ─────────────────────────────────────────────────────────────────────────────────

/// A content digest: `sha256:<64 lower-case hex>` (or `sha512:<128>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest {
    algorithm: String,
    hex: String,
}

impl Digest {
    /// The SHA-256 digest of `bytes`.
    #[must_use]
    pub fn sha256_of(bytes: &[u8]) -> Self {
        Self {
            algorithm: "sha256".into(),
            hex: hex::encode(Sha256::digest(bytes)),
        }
    }

    /// `sha256`.
    #[must_use]
    pub fn algorithm(&self) -> &str {
        &self.algorithm
    }

    /// The hex part.
    #[must_use]
    pub fn hex(&self) -> &str {
        &self.hex
    }

    /// The first `n` hex characters (the `sha-<12>` tag of decision 30 uses 12).
    #[must_use]
    pub fn short(&self, n: usize) -> &str {
        &self.hex[..n.min(self.hex.len())]
    }
}

impl FromStr for Digest {
    type Err = NameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (algorithm, hex) = s
            .split_once(':')
            .ok_or_else(|| bad(format!("`{s}` is not a digest (algorithm:hex)")))?;
        let len = match algorithm {
            "sha256" => 64,
            "sha512" => 128,
            other => return Err(bad(format!("digest algorithm `{other}` is not supported"))),
        };
        if hex.len() != len
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(bad(format!(
                "`{s}` is not a {algorithm} digest ({len} lower-case hex characters)"
            )));
        }
        Ok(Self {
            algorithm: algorithm.to_owned(),
            hex: hex.to_owned(),
        })
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algorithm, self.hex)
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

// ── platforms ───────────────────────────────────────────────────────────────────────────────

/// An image platform: `linux/amd64`, `linux/arm64`, `linux/arm/v7`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Platform {
    os: String,
    architecture: String,
    variant: Option<String>,
}

impl Platform {
    /// `linux/<arch>`, with the machine names agents report normalised to OCI's
    /// (`x86_64` → `amd64`, `aarch64` → `arm64`).
    #[must_use]
    pub fn linux(architecture: &str) -> Self {
        Self {
            os: "linux".into(),
            architecture: normalise_arch(architecture),
            variant: None,
        }
    }

    /// `linux`.
    #[must_use]
    pub fn os(&self) -> &str {
        &self.os
    }

    /// `amd64`.
    #[must_use]
    pub fn architecture(&self) -> &str {
        &self.architecture
    }

    /// `v7`, when there is one.
    #[must_use]
    pub fn variant(&self) -> Option<&str> {
        self.variant.as_deref()
    }
}

fn normalise_arch(arch: &str) -> String {
    match arch.to_ascii_lowercase().as_str() {
        "x86_64" | "x86-64" | "x64" => "amd64".into(),
        "aarch64" => "arm64".into(),
        other => other.to_owned(),
    }
}

fn platform_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 32
        && part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl FromStr for Platform {
    type Err = NameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split('/').collect();
        let lower: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
        let (os, arch, variant) = match lower.as_slice() {
            [os, arch] => (os, arch, None),
            [os, arch, variant] => (os, arch, Some(variant.clone())),
            _ => return Err(bad(format!("`{s}` is not a platform (os/arch[/variant])"))),
        };
        let architecture = normalise_arch(arch);
        if !platform_part(os)
            || !platform_part(&architecture)
            || !variant.as_deref().is_none_or(platform_part)
        {
            return Err(bad(format!("`{s}` is not a platform (os/arch[/variant])")));
        }
        Ok(Self {
            os: os.clone(),
            architecture,
            variant,
        })
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        if let Some(v) = &self.variant {
            write!(f, "/{v}")?;
        }
        Ok(())
    }
}

impl Serialize for Platform {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Platform {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

// ── repositories and references ─────────────────────────────────────────────────────────────

/// The longest repository name (registries refuse longer).
pub const MAX_NAME: usize = 255;

/// Whether `component` is one path component of a repository name: lower-case letters and
/// digits, joined by `.`, `_`, `__` or runs of `-`, never at either end.
fn path_component(component: &str) -> bool {
    let bytes = component.as_bytes();
    let Some((first, last)) = bytes.first().zip(bytes.last()) else {
        return false;
    };
    let alnum = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !alnum(first) || !alnum(last) {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if alnum(&b) {
            i += 1;
            continue;
        }
        // A separator: `.`, `_`, `__`, or a run of `-`.
        let start = i;
        match b {
            b'.' => i += 1,
            b'_' => {
                i += 1;
                if bytes.get(i) == Some(&b'_') {
                    i += 1;
                }
            }
            b'-' => {
                while bytes.get(i) == Some(&b'-') {
                    i += 1;
                }
            }
            _ => return false,
        }
        if i == start || !bytes.get(i).is_some_and(alnum) {
            return false;
        }
    }
    true
}

/// Checks a repository path (`team/project/web`): one or more components, at most
/// [`MAX_NAME`] characters.
///
/// # Errors
/// What is wrong with it.
pub fn check_repository(path: &str) -> Result<(), NameError> {
    if path.is_empty() || path.len() > MAX_NAME {
        return Err(bad(format!(
            "a repository name has 1 to {MAX_NAME} characters"
        )));
    }
    if !path.split('/').all(path_component) {
        return Err(bad(format!(
            "`{path}` is not a repository name (lower-case letters and digits, separated by `.`, `_`, `__` or `-`, in parts joined by `/`)"
        )));
    }
    Ok(())
}

/// Checks a tag: `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`.
///
/// # Errors
/// What is wrong with it.
pub fn check_tag(tag: &str) -> Result<(), NameError> {
    let ok = tag.len() <= 128
        && tag
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(bad(format!(
            "`{tag}` is not a tag (letters, digits, `_`, `.` and `-`, at most 128, not starting with `.` or `-`)"
        )))
    }
}

/// Whether `host` is a registry host (`registry.example.com`, `localhost:5000`, `10.0.0.4:5000`):
/// at most 253 bytes of labels joined by `.`, each one to 63 lowercase letters, digits and `-` that
/// neither starts nor ends with `-`, then an optional port from 1 to 65535. An empty or dot-only
/// label (`.`, `..`, `a..b`, a trailing `.`) and a port past 65535 or of 0 are not one, so a
/// reference never names a host its author did not mean.
fn registry_host(host: &str) -> bool {
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    name.len() <= 253
        && name.split('.').all(host_label)
        && port.is_none_or(|p| {
            !p.is_empty()
                && p.len() <= 5
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|p| p >= 1)
        })
}

/// Whether `label` is one label of a registry host ([`registry_host`]): one to 63 lowercase
/// letters, digits and `-`, neither first nor last a `-`.
fn host_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Where Docker Hub's registry API answers (references name it `docker.io`).
pub const DOCKER_HUB_API: &str = "registry-1.docker.io";

/// The host a registry's API answers at: Docker Hub's is [`DOCKER_HUB_API`], every other
/// registry's is its own (normalised) host.
#[must_use]
pub fn api_host(endpoint: &str) -> &str {
    if endpoint == DOCKER_HUB {
        DOCKER_HUB_API
    } else {
        endpoint
    }
}

/// Normalises a registry endpoint as people write it: lower case, no scheme, no trailing `/`,
/// `index.docker.io` and `registry-1.docker.io` as `docker.io`.
///
/// # Errors
/// An endpoint that is not a host with an optional port.
pub fn normalise_endpoint(endpoint: &str) -> Result<String, NameError> {
    let lower = endpoint.trim().to_ascii_lowercase();
    let host = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower)
        .trim_end_matches('/');
    let host = match host {
        "index.docker.io" | "registry-1.docker.io" => DOCKER_HUB,
        h => h,
    };
    if host.contains('/') || !registry_host(host) {
        return Err(bad(format!(
            "`{endpoint}` is not a registry host (a host name with an optional port)"
        )));
    }
    Ok(host.to_owned())
}

/// Whether the registry at `endpoint` (a host with an optional port) is on this machine, the one
/// case One reaches a registry over plain HTTP rather than HTTPS. The endpoint is read the way a
/// request to it is, as a URL parser reads `http://{endpoint}/`, and judged by the host that
/// parse names: `localhost`, `127.0.0.1` or `[::1]`, with nothing written around it.
///
/// So a user name in front of the host is refused (`localhost:80@evil.example.com` names
/// `evil.example.com`), and so is a name that only starts like a local one
/// (`localhost.evil.example.com`).
///
/// The three hosts are the ones the outbound policy's `check_url` lets through over plain HTTP,
/// which an external registry's address must also pass. They are fewer than the installation's
/// loopback rule (the http-api contract's `PublicUrl::is_loopback` also takes a `.localhost` name
/// and all of `127/8`): an endpoint is where One sends a registry credential, so only these three
/// go without TLS.
#[must_use]
pub fn on_this_machine(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(&format!("http://{endpoint}/")) else {
        return false;
    };
    url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// A reference to an image: `registry/repository[:tag][@digest]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Reference {
    registry: String,
    repository: String,
    tag: Option<String>,
    digest: Option<Digest>,
}

impl Reference {
    /// `registry/repository@digest`.
    ///
    /// # Errors
    /// A registry or repository that is not a valid name.
    pub fn by_digest(registry: &str, repository: &str, digest: Digest) -> Result<Self, NameError> {
        let registry = normalise_endpoint(registry)?;
        check_repository(repository)?;
        Ok(Self {
            registry,
            repository: repository.to_owned(),
            tag: None,
            digest: Some(digest),
        })
    }

    /// `registry/repository:tag`.
    ///
    /// # Errors
    /// A registry, repository or tag that is not a valid name.
    pub fn by_tag(registry: &str, repository: &str, tag: &str) -> Result<Self, NameError> {
        let registry = normalise_endpoint(registry)?;
        check_repository(repository)?;
        check_tag(tag)?;
        Ok(Self {
            registry,
            repository: repository.to_owned(),
            tag: Some(tag.to_owned()),
            digest: None,
        })
    }

    /// The registry host (`docker.io`, `registry.example.com:5000`).
    #[must_use]
    pub fn registry(&self) -> &str {
        &self.registry
    }

    /// The repository within the registry (`library/nginx`).
    #[must_use]
    pub fn repository(&self) -> &str {
        &self.repository
    }

    /// The tag, when the reference names one.
    #[must_use]
    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    /// The digest, when the reference names one.
    #[must_use]
    pub fn digest(&self) -> Option<&Digest> {
        self.digest.as_ref()
    }

    /// `registry/repository`.
    #[must_use]
    pub fn name(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }

    /// The same image pinned to `digest` (the tag is dropped: a pinned reference names one thing).
    #[must_use]
    pub fn pinned(&self, digest: Digest) -> Self {
        Self {
            registry: self.registry.clone(),
            repository: self.repository.clone(),
            tag: None,
            digest: Some(digest),
        }
    }
}

impl FromStr for Reference {
    type Err = NameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let input = s.trim();
        if input.is_empty() {
            return Err(bad("an image reference is empty"));
        }
        let (rest, digest) = match input.split_once('@') {
            Some((rest, digest)) => (rest, Some(digest.parse::<Digest>()?)),
            None => (input, None),
        };
        // A `:` after the last `/` starts the tag (one before it is a registry port).
        let last_slash = rest.rfind('/').map_or(0, |i| i + 1);
        let (name, tag) = match rest[last_slash..].rfind(':') {
            Some(i) => (&rest[..last_slash + i], Some(&rest[last_slash + i + 1..])),
            None => (rest, None),
        };
        let (registry, repository) = match name.split_once('/') {
            Some((first, path))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (normalise_endpoint(first)?, path.to_owned())
            }
            _ => (DOCKER_HUB.to_owned(), name.to_owned()),
        };
        let repository = if registry == DOCKER_HUB && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };
        check_repository(&repository)?;
        if let Some(tag) = tag {
            check_tag(tag)?;
        }
        Ok(Self {
            registry,
            repository,
            tag: tag.map(str::to_owned),
            digest,
        })
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.repository)?;
        if let Some(tag) = &self.tag {
            write!(f, ":{tag}")?;
        }
        if let Some(digest) = &self.digest {
            write!(f, "@{digest}")?;
        }
        Ok(())
    }
}

impl Serialize for Reference {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Reference {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Digest, Platform, Reference, check_repository, check_tag, normalise_endpoint,
        on_this_machine,
    };

    const D: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn docker_hub_names_take_their_defaults() {
        let r: Reference = "nginx".parse().unwrap();
        assert_eq!(r.to_string(), "docker.io/library/nginx");
        assert_eq!(r.tag(), None, "no tag is invented: resolving decides");
        let r: Reference = "bitnami/redis:7.2".parse().unwrap();
        assert_eq!(r.to_string(), "docker.io/bitnami/redis:7.2");
        let r: Reference = "index.docker.io/library/alpine:3".parse().unwrap();
        assert_eq!(r.registry(), "docker.io");
    }

    #[test]
    fn a_registry_with_a_port_is_not_a_tag() {
        let r: Reference = "localhost:5000/team/web:1.2".parse().unwrap();
        assert_eq!(r.registry(), "localhost:5000");
        assert_eq!(r.repository(), "team/web");
        assert_eq!(r.tag(), Some("1.2"));
        let r: Reference = format!("registry.example.com:443/a/b@{D}").parse().unwrap();
        assert_eq!(r.tag(), None);
        assert_eq!(r.digest().map(ToString::to_string).as_deref(), Some(D));
        let both: Reference = format!("ghcr.io/acme/web:v1@{D}").parse().unwrap();
        assert_eq!(both.to_string(), format!("ghcr.io/acme/web:v1@{D}"));
        assert_eq!(
            both.pinned(both.digest().unwrap().clone()).to_string(),
            format!("ghcr.io/acme/web@{D}")
        );
    }

    #[test]
    fn bad_names_are_refused() {
        for bad in [
            "",
            "Upper/case",
            "a//b",
            "-lead",
            "trail-",
            "a..b",
            "a___b",
            "ghcr.io/acme/web:-x",
            "ghcr.io/acme/web@sha256:abc",
            "ghcr.io/acme/web@md5:0123",
        ] {
            assert!(bad.parse::<Reference>().is_err(), "{bad} parsed");
        }
        assert!(check_repository("a__b/c-d/e.f/g---h").is_ok());
        assert!(check_repository(&"a".repeat(256)).is_err());
        assert!(check_tag("sha-0123456789ab").is_ok());
        assert!(check_tag(".hidden").is_err());
        assert!(check_tag(&"t".repeat(129)).is_err());
    }

    #[test]
    fn endpoints_are_normalised() {
        assert_eq!(
            normalise_endpoint("HTTPS://Registry.Example.com/").unwrap(),
            "registry.example.com"
        );
        assert_eq!(
            normalise_endpoint("registry-1.docker.io").unwrap(),
            "docker.io"
        );
        assert!(normalise_endpoint("registry.example.com/path").is_err());
        assert!(normalise_endpoint("host:port").is_err());
    }

    /// A registry host is a host name a registry has, labels of lowercase letters, digits and `-`
    /// joined by `.`, with a port from 1 to 65535. A looser reader would take `./app:1` and
    /// `../web:dev` as the hosts `.` and `..`, and `-.x`, `a..b`, `a-.b`, a trailing `.`, a label
    /// of 64 bytes and the ports 0 and 99999 as hosts too.
    #[test]
    fn a_registry_host_is_a_host_name_with_a_port_in_range() {
        let long = format!("{}.example.com", "a".repeat(64));
        for host in [
            ".",
            "..",
            "-.x",
            "x.-y",
            "a..b",
            "a-.b",
            "example.com.",
            ".example.com",
            long.as_str(),
            "localhost:0",
            "localhost:99999",
            "localhost:65536",
            "localhost:",
            ":5000",
        ] {
            assert!(normalise_endpoint(host).is_err(), "{host} is a host");
        }
        for host in [
            "registry.example.com",
            "localhost",
            "localhost:1",
            "localhost:5000",
            "10.0.0.4:5000",
            "a-b.example.com:65535",
            "xn--bcher-kva.example",
        ] {
            assert_eq!(
                normalise_endpoint(host).ok().as_deref(),
                Some(host),
                "{host}"
            );
        }
        for image in [
            "./app:1",
            "../web:dev",
            "-.x/app:1",
            "a..b/app:1",
            "localhost:99999/app:1",
            "localhost:0/app",
        ] {
            assert!(image.parse::<Reference>().is_err(), "{image} parsed");
        }
        let r: Reference = "registry.example.com:65535/team/web:1".parse().unwrap();
        assert_eq!(r.registry(), "registry.example.com:65535");
    }

    #[test]
    fn a_registry_on_this_machine_is_judged_by_its_parsed_host() {
        for local in [
            "localhost",
            "localhost:5000",
            "127.0.0.1:5000",
            "[::1]:5000",
            // The parser writes these as `127.0.0.1`, where a request to them goes.
            "127.1:5000",
            "0x7f.0.0.1:5000",
        ] {
            assert!(on_this_machine(local), "{local}");
        }
        for elsewhere in ["registry.example.com", "docker.io", "10.0.0.4:5000", ""] {
            assert!(!on_this_machine(elsewhere), "{elsewhere}");
        }
    }

    #[test]
    fn a_user_name_in_front_of_a_local_host_is_not_this_machine() {
        // The host is what follows the `@`; a user name in front of a local one is refused too.
        for endpoint in [
            "localhost:80@evil.example.com",
            "127.0.0.1:5000@evil.example.com",
            "[::1]:5000@evil.example.com",
            "user@localhost:5000",
        ] {
            assert!(!on_this_machine(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn a_name_that_only_starts_like_a_local_one_is_not_this_machine() {
        for endpoint in [
            "localhost.evil.example.com",
            "localhost.evil.example.com:5000",
            "127.0.0.1.evil.example.com",
            "localhosted.example.com",
        ] {
            assert!(!on_this_machine(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn anything_after_a_local_host_is_not_this_machine() {
        for endpoint in [
            "localhost:5000/evil",
            "localhost:5000?evil",
            "localhost:5000#evil",
        ] {
            assert!(!on_this_machine(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn loopback_forms_outside_the_outbound_three_are_not_this_machine() {
        // `PublicUrl::is_loopback` takes the first two; a registry endpoint keeps to the three
        // hosts the outbound policy reaches over plain HTTP.
        for endpoint in [
            "127.0.0.2:5000",
            "one.localhost:5000",
            "localhost.:5000",
            "[::]:5000",
            "0.0.0.0:5000",
        ] {
            assert!(!on_this_machine(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn digests_and_platforms_round_trip() {
        let d: Digest = D.parse().unwrap();
        assert_eq!(d.short(12), "0123456789ab");
        assert_eq!(serde_json::to_value(&d).unwrap(), serde_json::json!(D));
        assert_eq!(
            Digest::sha256_of(b"").hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let p: Platform = "linux/x86_64".parse().unwrap();
        assert_eq!(p.to_string(), "linux/amd64");
        assert_eq!(Platform::linux("aarch64").to_string(), "linux/arm64");
        assert_eq!(
            "linux/arm/v7".parse::<Platform>().unwrap().variant(),
            Some("v7")
        );
        assert!("linux".parse::<Platform>().is_err());
        assert!("linux/amd64/v1/x".parse::<Platform>().is_err());
    }
}
