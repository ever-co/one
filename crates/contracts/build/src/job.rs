//! What a builder is asked to build (spec 032 decisions 7, 14–17, 20): a [`BuildJob`]. It carries
//! everything the builder needs and nothing it should look up: the checkout, the strategy's
//! options, plain build arguments, secret values (delivered to a tmpfs, never arguments or
//! files of the context), the platforms, the cache to import and export, where to push with
//! which short-lived grant, and the limits.

use std::collections::BTreeMap;
use std::fmt;

use ever_one_core::WorkspaceId;
use ever_one_image_registry_api::reference::{check_repository, check_tag, normalise_endpoint};
use ever_one_image_registry_api::{Platform, Reference, RegistryGrant, ScopeAction};
use serde::{Deserialize, Serialize};

use crate::Strategy;

/// The longest Dockerfile a job carries inline.
pub const MAX_INLINE_DOCKERFILE: usize = 64 * 1024;

/// The longest a build may run (decision 20: 30 minutes by default, up to 120).
pub const MAX_TIMEOUT_SECS: u32 = 120 * 60;
/// A build's timeout when nothing says otherwise.
pub const DEFAULT_TIMEOUT_SECS: u32 = 30 * 60;

/// A value that must reach the builder but never a log line: a clone credential, a presigned
/// URL, a build secret. Serialised as itself (it travels to the builder on purpose); `Debug`
/// prints `<redacted>`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sensitive(String);

impl Sensitive {
    /// Wraps a value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The characters, for the one place that uses them.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Sensitive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Where the source comes from (decision 14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Checkout {
    /// A Git repository at one commit.
    Git {
        /// The clone URL (no credential in it).
        url: String,
        /// The commit to check out.
        commit: String,
        /// A shallow clone's depth, when shallow.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<u32>,
        /// Check out submodules.
        #[serde(default)]
        submodules: bool,
        /// Fetch Git LFS objects.
        #[serde(default)]
        lfs: bool,
        /// How the clone authenticates: the credential H08 minted for this checkout.
        #[serde(default)]
        auth: GitAuth,
    },
    /// An uploaded archive, fetched by a presigned URL valid 15 minutes.
    Upload {
        /// The presigned URL.
        url: Sensitive,
        /// The archive's SHA-256, checked after download.
        sha256: String,
    },
}

/// How a Git clone authenticates (H08's clone credential, minted for one checkout).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitAuth {
    /// None: a public repository.
    #[default]
    None,
    /// An HTTP header on every request (`Authorization: Basic …`).
    Header {
        /// The header's name.
        name: String,
        /// Its value.
        value: Sensitive,
    },
    /// An SSH key, with the host keys the builder pins.
    SshKey {
        /// The private key.
        private: Sensitive,
        /// `known_hosts` lines.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known_hosts: Option<String>,
    },
}

/// How secrets reach `RUN` steps (decision 7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretsMode {
    /// The Dockerfile mounts the secrets it uses (`RUN --mount=type=secret,id=NAME`).
    #[default]
    Mount,
    /// Every `RUN` gets every secret mounted as an environment variable, so a Dockerfile that
    /// reads `$NAME` works unchanged.
    Rewrite,
}

/// Whether the build may write shared state (decision 17).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    /// The workspace's own commits: imports and exports cache.
    #[default]
    Trusted,
    /// A fork's pull request: imports the default branch's cache read-only, never exports.
    Untrusted,
}

/// The cache a build imports and exports (decision 17).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheSpec {
    /// Registry cache references to import (`registry.example.com/acme/shop/web/cache:main`), in
    /// order: tags in the registry of an output's grant, which allows pulling them
    /// ([`BuildJob::validate`]).
    #[serde(default)]
    pub import: Vec<String>,
    /// The registry cache reference to export to (`mode=max`), when the build may: a tag in the
    /// registry of an output's grant, which allows pushing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<String>,
}

/// An image the build pushes: where, under which tags, with which grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageOutput {
    /// The repository within the grant's registry (`acme/shop/web`).
    pub repository: String,
    /// Tags to write besides the digest (`sha-<12>`, `bld-<id>`, `ref-<label>`; never `latest`).
    pub tags: Vec<String>,
    /// The push grant: pull and push on `repository`, and on `<repository>/cache` when the build
    /// keeps cache (pull only for an untrusted build, none for a `no_cache` one).
    pub grant: RegistryGrant,
}

/// What the build attaches to its images (decision 32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attest {
    /// An SPDX SBOM.
    pub sbom: bool,
    /// A SLSA provenance statement (`mode=max`).
    pub provenance: bool,
}

impl Default for Attest {
    fn default() -> Self {
        Self {
            sbom: true,
            provenance: true,
        }
    }
}

/// The resources a build may use (decision 20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Wall-clock seconds before the build ends `timed_out`.
    pub timeout_secs: u32,
    /// CPUs, where the builder caps them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Memory in MiB, where the builder caps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    /// Scratch disk in GiB, where the builder caps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_gib: Option<u32>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            cpus: None,
            memory_mib: None,
            scratch_gib: None,
        }
    }
}

/// The Cloud Native Buildpacks builder a `buildpacks` build uses when the resource names none
/// (spec Q-H11-6): Paketo's Jammy base builder, pinned by digest (its lifecycle 0.21, `linux/amd64`).
pub const DEFAULT_CNB_BUILDER: &str = "docker.io/paketobuildpacks/builder-jammy-base@sha256:752d99f25c776acff1eae51f6730b88cf103df0a13a7d75f3d5e26689d088d43";

/// Where a local-mode build's image goes (decision 29, `builds.registry: local`): the engine of
/// the node it ran on, under `name` (in [`LOCAL_REGISTRY`]), never a registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalOutput {
    /// The image's name (`ever.local/<workspace>/<resource>`).
    pub name: String,
}

impl LocalOutput {
    /// The reference the build's image tarball holds: the name, tagged with the build id.
    #[must_use]
    pub fn reference(&self, build_id: &str) -> String {
        format!("{}:{build_id}", self.name)
    }
}

/// The name a local-mode image lives under: never a registry's host (it has no dot-separated
/// domain one could own), so a reference in it is never pulled.
pub const LOCAL_REGISTRY: &str = "ever.local";

/// What a `buildpacks` build runs (decision 10): the lifecycle of a builder image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildpacksSpec {
    /// The builder image, pinned by digest (`name@sha256:…`).
    pub builder: String,
}

/// Whether `image` names an image by digest: `name@sha256:<64 hex>`.
#[must_use]
pub fn pinned(image: &str) -> bool {
    image.split_once("@sha256:").is_some_and(|(name, hex)| {
        !name.is_empty()
            && !name.contains(char::is_whitespace)
            && hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// What a `detect` or `static` build tells the builder's detector: commands in place of the
/// detected ones, and how a static site is served.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectSpec {
    /// The install command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    /// The build command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The start command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// The port, when the resource names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Strategy `static`: the directory the build leaves its files in, relative to the root
    /// directory (the detected one when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// Strategy `static`: a path that does not exist answers `index.html` (the framework's preset
    /// decides when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spa: Option<bool>,
}

/// One build, as its builder runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildJob {
    /// The build's id (`bld_<ULID>`).
    pub build_id: String,
    /// The workspace it belongs to (a builder keeps workspaces' state apart).
    pub workspace: WorkspaceId,
    /// How to build.
    pub strategy: Strategy,
    /// Where the source comes from.
    pub checkout: Checkout,
    /// The directory of the repository the resource lives in (`.` for the root).
    #[serde(default = "dot")]
    pub root_dir: String,
    /// The build context, relative to the repository's root.
    #[serde(default = "dot")]
    pub context: String,
    /// The Dockerfile, relative to the repository's root (strategy `dockerfile`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    /// The Dockerfile's text when One wrote it (strategy `detect`, at most
    /// [`MAX_INLINE_DOCKERFILE`] bytes): the builder places it in the context and builds it in
    /// place of `dockerfile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile_inline: Option<String>,
    /// Strategy `detect`: what the builder's detector is told (it reads the checkout with
    /// `ever-one-build-detect` and writes the Dockerfile itself, decision 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detect: Option<DetectSpec>,
    /// Strategy `buildpacks`: the builder whose lifecycle builds and publishes the image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buildpacks: Option<BuildpacksSpec>,
    /// The Dockerfile stage to build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Plain build arguments (`--build-arg`).
    #[serde(default)]
    pub args: BTreeMap<String, String>,
    /// Build secrets by name (`--secret id=<NAME>`), values delivered to a tmpfs.
    #[serde(default)]
    pub secrets: BTreeMap<String, Sensitive>,
    /// How `RUN` steps get the secrets.
    #[serde(default)]
    pub secrets_mode: SecretsMode,
    /// The platforms to build (one image per platform; two or more make an index).
    pub platforms: Vec<Platform>,
    /// Cache to import and export.
    #[serde(default)]
    pub cache: CacheSpec,
    /// Where the images go.
    pub outputs: Vec<ImageOutput>,
    /// Local mode (decision 29): the image stays in the builder node's engine, pushed nowhere;
    /// `outputs` is then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalOutput>,
    /// SBOM and provenance.
    #[serde(default)]
    pub attest: Attest,
    /// Time, CPU, memory and disk.
    #[serde(default)]
    pub limits: Limits,
    /// Trusted or a fork's.
    #[serde(default)]
    pub trust: Trust,
    /// Build without any cache.
    #[serde(default)]
    pub no_cache: bool,
    /// Add the engine's plain progress to the log (decision 22's "debug").
    #[serde(default)]
    pub debug: bool,
    /// Extra certificate authorities to trust, by registry host (decision 16): PEM bundles the
    /// workspace keeps for its private registries. The builder trusts them for pulls, pushes and
    /// the read-back; they never go into an image.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub registry_cas: BTreeMap<String, String>,
}

/// The most registries a job names a certificate authority for.
pub const MAX_REGISTRY_CAS: usize = 16;
/// The largest PEM bundle a job carries for one registry.
pub const MAX_CA_BUNDLE: usize = 256 * 1024;

/// A registry host: letters, digits, `.` and `-`, with an optional `:port`.
#[must_use]
pub fn registry_host(host: &str) -> bool {
    let (name, port) = host.split_once(':').unwrap_or((host, ""));
    !name.is_empty()
        && name.len() <= 253
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !name.starts_with(['.', '-'])
        && (port.is_empty() || (port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())))
}

fn dot() -> String {
    ".".into()
}

/// Prefixes of build arguments a build may not set (decision 15): they steer the engine itself.
pub const RESERVED_ARG_PREFIXES: [&str; 2] = ["DOCKER_", "BUILDKIT_"];

/// Build values the platform always passes (decision 15).
pub const PREDEFINED_ARGS: [&str; 3] = ["EVER_ONE_GIT_SHA", "EVER_ONE_GIT_REF", "EVER_ONE_BUILD"];

/// Why a job is not one a builder may run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct JobError(pub String);

fn variable_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A path inside the repository: relative, no `..`, no absolute or drive prefix.
fn inside(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path.contains(':')
        && path.split(['/', '\\']).all(|part| part != "..")
}

impl BuildJob {
    /// Checks what every builder relies on: an id, a platform, an output, tags that are tags (and
    /// never `latest`, decision 30), argument and secret names that are names and not reserved,
    /// paths inside the repository, a timeout within bounds, an untrusted build that exports no
    /// cache, cache references within the build's grants ([`Self::validate_cache`]), and a
    /// `buildpacks` build its builder can run ([`Self::validate_buildpacks`]).
    ///
    /// # Errors
    /// The first problem, in words.
    pub fn validate(&self) -> Result<(), JobError> {
        let err = |why: String| Err(JobError(why));
        if !self.build_id.starts_with("bld_") || self.build_id.len() > 64 {
            return err(format!("`{}` is not a build id (bld_…)", self.build_id));
        }
        if self.platforms.is_empty() {
            return err("a build needs at least one platform".into());
        }
        if self.outputs.is_empty() && self.local.is_none() {
            return err("a build needs at least one image to push".into());
        }
        for output in &self.outputs {
            check_repository(&output.repository).map_err(|e| JobError(e.0))?;
            if !output.grant.allows(
                &output.repository,
                ever_one_image_registry_api::ScopeAction::Push,
            ) {
                return err(format!(
                    "the grant for `{}` does not allow pushing it",
                    output.repository
                ));
            }
            for tag in &output.tags {
                check_tag(tag).map_err(|e| JobError(e.0))?;
                if tag == "latest" {
                    return err(
                        "images are never tagged `latest`: they are pushed by digest".into(),
                    );
                }
            }
        }
        for name in self.args.keys() {
            if !variable_name(name) {
                return err(format!("`{name}` is not a build argument name"));
            }
            if RESERVED_ARG_PREFIXES.iter().any(|p| name.starts_with(p)) {
                return err(format!(
                    "`{name}` steers the build engine and cannot be a build argument"
                ));
            }
        }
        for name in self.secrets.keys() {
            if !variable_name(name) {
                return err(format!("`{name}` is not a build secret name"));
            }
            if self.args.contains_key(name) {
                return err(format!(
                    "`{name}` is both a build argument and a build secret"
                ));
            }
        }
        for (what, path) in [
            ("root_dir", Some(&self.root_dir)),
            ("context", Some(&self.context)),
            ("dockerfile", self.dockerfile.as_ref()),
        ] {
            if let Some(path) = path
                && !(path == "." || inside(path))
            {
                return err(format!(
                    "{what} `{path}` is not a path inside the repository"
                ));
            }
        }
        match (self.strategy, &self.dockerfile_inline) {
            (Strategy::Detect | Strategy::Static, None) if self.detect.is_none() => {
                return err(
                    "a `detect` or `static` build carries what its detector is told, or the Dockerfile One wrote"
                        .to_owned(),
                );
            }
            (_, Some(text)) if text.is_empty() || text.len() > MAX_INLINE_DOCKERFILE => {
                return err(format!(
                    "an inline Dockerfile has 1 to {MAX_INLINE_DOCKERFILE} bytes"
                ));
            }
            _ => {}
        }
        if self.limits.timeout_secs == 0 || self.limits.timeout_secs > MAX_TIMEOUT_SECS {
            return err(format!(
                "a build's timeout is 1 to {MAX_TIMEOUT_SECS} seconds"
            ));
        }
        if self.trust == Trust::Untrusted && self.cache.export.is_some() {
            return err("an untrusted build never exports cache".into());
        }
        self.validate_buildpacks()?;
        self.validate_local()?;
        self.validate_cache()?;
        self.validate_cas()
    }

    /// The registry cache (decision 17): each reference names a tag, and no digest, in the registry
    /// of an output's grant and within that grant's scopes, pull to import and push to export. So
    /// no builder reads a cache from, or writes one to, a registry or a repository the build was
    /// not granted (a reference without its host resolves to Docker Hub, or to its first part when
    /// that looks like a host, such as a namespace `acme.io`, and the cache would be read from and
    /// written to there).
    fn validate_cache(&self) -> Result<(), JobError> {
        let imports = self.cache.import.iter().map(|r| (r, ScopeAction::Pull));
        let export = self.cache.export.iter().map(|r| (r, ScopeAction::Push));
        for (text, action) in imports.chain(export) {
            let reference: Reference =
                text.parse()
                    .map_err(|e: ever_one_image_registry_api::NameError| {
                        JobError(format!(
                            "the cache reference `{text}` is not an image reference: {e}"
                        ))
                    })?;
            // What is checked is what runs: a builder hands the text on as it is, so a space around
            // it or a host not in lower case is refused rather than read as the reference it parses
            // to.
            if reference.to_string() != *text {
                return Err(JobError(format!(
                    "the cache reference `{text}` is not written as a builder reads it, `{reference}`"
                )));
            }
            if reference.tag().is_none() || reference.digest().is_some() {
                return Err(JobError(format!(
                    "the cache reference `{text}` names a tag, and no digest"
                )));
            }
            let granted = self.outputs.iter().any(|o| {
                normalise_endpoint(&o.grant.registry).is_ok_and(|r| r == reference.registry())
                    && o.grant.allows(reference.repository(), action)
            });
            if !granted {
                return Err(JobError(format!(
                    "the cache reference `{text}` is outside the build's grants: no grant allows {} on `{}` in `{}`",
                    action.as_str(),
                    reference.repository(),
                    reference.registry()
                )));
            }
        }
        Ok(())
    }

    /// A local-mode build (decision 29): a name in [`LOCAL_REGISTRY`], nothing pushed, one
    /// platform (the node's own), no registry cache, and a strategy that makes one image (not
    /// `buildpacks`, whose lifecycle pushes to a registry).
    fn validate_local(&self) -> Result<(), JobError> {
        let Some(local) = &self.local else {
            return Ok(());
        };
        let err = |why: &str| Err(JobError(why.to_owned()));
        let inside = local
            .name
            .strip_prefix(LOCAL_REGISTRY)
            .and_then(|rest| rest.strip_prefix('/'));
        if inside.is_none_or(|repo| check_repository(repo).is_err()) {
            return Err(JobError(format!(
                "a local image is named `{LOCAL_REGISTRY}/<name>`, not `{}`",
                local.name
            )));
        }
        if !self.outputs.is_empty() {
            return err("a local build pushes nothing: it has no image outputs");
        }
        if self.platforms.len() != 1 {
            return err("a local build makes its node's own platform only");
        }
        if !self.cache.import.is_empty() || self.cache.export.is_some() {
            return err("a local build keeps no registry cache");
        }
        if self.strategy == Strategy::Buildpacks {
            return err(
                "a `buildpacks` build publishes to a registry: it cannot run in local mode",
            );
        }
        Ok(())
    }

    /// A `buildpacks` build (decision 10): a builder pinned by digest, one platform (the
    /// lifecycle builds for the builder's own), one registry for every tag (the lifecycle
    /// publishes to one), and no build secret: the lifecycle pushes the image itself, so it
    /// cannot be checked for their values before the push (decision 15).
    fn validate_buildpacks(&self) -> Result<(), JobError> {
        let err = |why: &str| Err(JobError(why.to_owned()));
        if self.strategy != Strategy::Buildpacks {
            return Ok(());
        }
        let Some(spec) = &self.buildpacks else {
            return err("a `buildpacks` build names its builder image");
        };
        if !pinned(&spec.builder) {
            return Err(JobError(format!(
                "the builder `{}` is not pinned by digest (name@sha256:…)",
                spec.builder
            )));
        }
        if self.platforms.len() != 1 {
            return err(
                "a `buildpacks` build makes one platform's image: the builder's lifecycle builds for its own",
            );
        }
        if !self.secrets.is_empty() {
            return err(
                "a `buildpacks` build takes no build secret: its lifecycle pushes the image itself, so One cannot check the image for the secrets' values before the push; use a Dockerfile, or a plain build variable",
            );
        }
        if self
            .outputs
            .iter()
            .any(|o| o.grant.registry != self.outputs[0].grant.registry)
        {
            return err("a `buildpacks` build pushes to one registry");
        }
        Ok(())
    }

    /// The registries' certificate authorities: at most [`MAX_REGISTRY_CAS`], each a registry
    /// host's PEM bundle of at most [`MAX_CA_BUNDLE`] bytes.
    fn validate_cas(&self) -> Result<(), JobError> {
        if self.registry_cas.len() > MAX_REGISTRY_CAS {
            return Err(JobError(format!(
                "a build trusts certificate authorities for at most {MAX_REGISTRY_CAS} registries"
            )));
        }
        for (host, pem) in &self.registry_cas {
            if !registry_host(host) {
                return Err(JobError(format!("`{host}` is not a registry host")));
            }
            if pem.len() > MAX_CA_BUNDLE || !pem.contains("-----BEGIN CERTIFICATE-----") {
                return Err(JobError(format!(
                    "the certificate authority for `{host}` is not a PEM bundle of at most {MAX_CA_BUNDLE} bytes"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::WorkspaceId;
    use ever_one_image_registry_api::{GrantSecret, Platform, RegistryGrant, RepoScope};
    use time::{Duration, OffsetDateTime};

    use super::{BuildJob, Checkout, ImageOutput, Sensitive, Trust};
    use crate::Strategy;

    pub(crate) fn job() -> BuildJob {
        BuildJob {
            build_id: "bld_01JC0000000000000000000001".into(),
            workspace: WorkspaceId::new(),
            strategy: Strategy::Dockerfile,
            checkout: Checkout::Git {
                url: "https://git.example.com/acme/shop.git".into(),
                commit: "0123456789abcdef0123456789abcdef01234567".into(),
                depth: Some(1),
                submodules: false,
                lfs: false,
                auth: super::GitAuth::Header {
                    name: "Authorization".into(),
                    value: Sensitive::new("clone-secret"),
                },
            },
            root_dir: ".".into(),
            context: ".".into(),
            dockerfile: Some("Dockerfile".into()),
            dockerfile_inline: None,
            detect: None,
            buildpacks: None,
            target: Some("runtime".into()),
            args: BTreeMap::from([("NODE_ENV".into(), "production".into())]),
            secrets: BTreeMap::from([("NPM_TOKEN".into(), Sensitive::new("npm-secret"))]),
            secrets_mode: super::SecretsMode::Mount,
            platforms: vec![Platform::linux("amd64")],
            cache: super::CacheSpec::default(),
            outputs: vec![ImageOutput {
                repository: "acme/shop/web".into(),
                tags: vec!["sha-0123456789ab".into(), "bld-01jc".into()],
                grant: RegistryGrant {
                    registry: "registry.example.com".into(),
                    username: "bld".into(),
                    secret: GrantSecret::Token("push-secret".into()),
                    scopes: vec![RepoScope::push("acme/shop/web")],
                    expires_at: OffsetDateTime::now_utc() + Duration::minutes(5),
                },
            }],
            local: None,
            attest: super::Attest::default(),
            limits: super::Limits::default(),
            trust: Trust::Trusted,
            no_cache: false,
            debug: false,
            registry_cas: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn a_job_never_prints_a_credential_or_a_secret() {
        let job = job();
        let printed = format!("{job:?}");
        for secret in ["clone-secret", "npm-secret", "push-secret"] {
            assert!(!printed.contains(secret), "{secret} printed: {printed}");
        }
        let wire = serde_json::to_string(&job).unwrap();
        assert!(wire.contains("npm-secret"), "the builder still receives it");
        assert_eq!(serde_json::from_str::<BuildJob>(&wire).unwrap(), job);
    }

    const PEM: &str = "-----BEGIN CERTIFICATE-----
MIIB
-----END CERTIFICATE-----
";

    #[test]
    fn a_job_trusts_certificate_authorities_by_registry_host() {
        let mut j = job();
        j.registry_cas
            .insert("registry.example.com:5000".into(), PEM.into());
        j.validate().unwrap();
        let text = serde_json::to_string(&j).unwrap();
        assert!(text.contains("registry_cas"));
        // An empty map is not written, and an older job without it reads.
        assert!(
            !serde_json::to_string(&job())
                .unwrap()
                .contains("registry_cas")
        );
        for host in ["registry.example.com", "localhost:5000", "10.0.0.5:443"] {
            assert!(super::registry_host(host), "{host}");
        }
        for host in ["", ".example.com", "a b", "x:port", "x:123456", "a/b"] {
            assert!(!super::registry_host(host), "{host}");
        }
    }

    #[test]
    fn a_local_job_pushes_nothing_and_builds_its_nodes_platform() {
        type Flaw = Box<dyn Fn(&mut BuildJob)>;
        let local = || {
            let mut j = job();
            j.outputs.clear();
            j.local = Some(super::LocalOutput {
                name: "ever.local/ws/shop/web".into(),
            });
            j
        };
        local().validate().unwrap();
        let cases: Vec<(&str, Flaw)> = vec![
            (
                "is named `ever.local/<name>`",
                Box::new(|j| j.local.as_mut().unwrap().name = "ghcr.io/acme/web".into()),
            ),
            (
                "is named `ever.local/<name>`",
                Box::new(|j| j.local.as_mut().unwrap().name = "ever.local/".into()),
            ),
            (
                "has no image outputs",
                Box::new(|j| j.outputs = job().outputs),
            ),
            (
                "its node's own platform",
                Box::new(|j| j.platforms.push(Platform::linux("arm64"))),
            ),
            (
                "keeps no registry cache",
                Box::new(|j| j.cache.import.push("r/c:main".into())),
            ),
            (
                "cannot run in local mode",
                Box::new(|j| {
                    j.strategy = crate::Strategy::Buildpacks;
                    j.buildpacks = Some(super::BuildpacksSpec {
                        builder: super::DEFAULT_CNB_BUILDER.into(),
                    });
                    j.secrets.clear();
                }),
            ),
        ];
        for (expected, change) in cases {
            let mut j = local();
            change(&mut j);
            let why = j.validate().unwrap_err().0;
            assert!(why.contains(expected), "expected `{expected}`, got `{why}`");
        }
    }

    #[test]
    fn a_buildpacks_job_names_a_pinned_builder() {
        type Flaw = Box<dyn Fn(&mut BuildJob)>;
        assert!(super::pinned(super::DEFAULT_CNB_BUILDER));
        assert!(!super::pinned("paketobuildpacks/builder-jammy-base:latest"));
        assert!(!super::pinned(&format!("b@sha256:{}", "A".repeat(64))));
        assert!(!super::pinned(&format!("@sha256:{}", "a".repeat(64))));
        let mut j = job();
        j.strategy = crate::Strategy::Buildpacks;
        j.buildpacks = Some(super::BuildpacksSpec {
            builder: super::DEFAULT_CNB_BUILDER.into(),
        });
        j.secrets.clear();
        j.validate().unwrap();
        let back: BuildJob = serde_json::from_value(serde_json::to_value(&j).unwrap()).unwrap();
        assert_eq!(back, j);
        let cases: Vec<(&str, Flaw)> = vec![
            (
                "names its builder image",
                Box::new(|j| j.strategy = crate::Strategy::Buildpacks),
            ),
            (
                "not pinned by digest",
                Box::new(|j| {
                    j.strategy = crate::Strategy::Buildpacks;
                    j.buildpacks = Some(super::BuildpacksSpec {
                        builder: "paketobuildpacks/builder-jammy-base:latest".into(),
                    });
                }),
            ),
            (
                "takes no build secret",
                Box::new(|j| {
                    j.strategy = crate::Strategy::Buildpacks;
                    j.buildpacks = Some(super::BuildpacksSpec {
                        builder: super::DEFAULT_CNB_BUILDER.into(),
                    });
                }),
            ),
            (
                "one platform's image",
                Box::new(|j| {
                    j.strategy = crate::Strategy::Buildpacks;
                    j.buildpacks = Some(super::BuildpacksSpec {
                        builder: super::DEFAULT_CNB_BUILDER.into(),
                    });
                    j.secrets.clear();
                    j.platforms.push(Platform::linux("arm64"));
                }),
            ),
            (
                "pushes to one registry",
                Box::new(|j| {
                    j.strategy = crate::Strategy::Buildpacks;
                    j.buildpacks = Some(super::BuildpacksSpec {
                        builder: super::DEFAULT_CNB_BUILDER.into(),
                    });
                    j.secrets.clear();
                    let mut mirror = j.outputs[0].clone();
                    mirror.grant.registry = "mirror.example.com".into();
                    j.outputs.push(mirror);
                }),
            ),
        ];
        for (expected, change) in cases {
            let mut j = job();
            change(&mut j);
            let why = j.validate().unwrap_err().0;
            assert!(why.contains(expected), "expected `{expected}`, got `{why}`");
        }
    }

    #[test]
    fn a_valid_job_validates_and_each_flaw_is_named() {
        type Flaw = Box<dyn Fn(&mut BuildJob)>;
        job().validate().unwrap();
        let cases: Vec<(&str, Flaw)> = vec![
            ("bld_", Box::new(|j| j.build_id = "x".into())),
            ("platform", Box::new(|j| j.platforms.clear())),
            ("image to push", Box::new(|j| j.outputs.clear())),
            (
                "latest",
                Box::new(|j| j.outputs[0].tags.push("latest".into())),
            ),
            (
                "not a tag",
                Box::new(|j| j.outputs[0].tags.push("-x".into())),
            ),
            (
                "does not allow pushing",
                Box::new(|j| j.outputs[0].repository = "acme/shop/worker".into()),
            ),
            (
                "steers the build engine",
                Box::new(|j| {
                    j.args.insert("BUILDKIT_INLINE_CACHE".into(), "1".into());
                }),
            ),
            (
                "not a registry host",
                Box::new(|j| {
                    j.registry_cas
                        .insert("registry.example.com/x".into(), PEM.into());
                }),
            ),
            (
                "not a PEM bundle",
                Box::new(|j| {
                    j.registry_cas
                        .insert("registry.example.com".into(), "not a certificate".into());
                }),
            ),
            (
                "not a build argument name",
                Box::new(|j| {
                    j.args.insert("1x".into(), String::new());
                }),
            ),
            (
                "both a build argument and a build secret",
                Box::new(|j| {
                    j.args.insert("NPM_TOKEN".into(), String::new());
                }),
            ),
            (
                "inside the repository",
                Box::new(|j| j.context = "../other".into()),
            ),
            (
                "inside the repository",
                Box::new(|j| j.dockerfile = Some("/etc/Dockerfile".into())),
            ),
            ("timeout", Box::new(|j| j.limits.timeout_secs = 121 * 60)),
            (
                "never exports cache",
                Box::new(|j| {
                    j.trust = Trust::Untrusted;
                    j.cache.export = Some("registry.example.com/acme/shop/web/cache:pr-7".into());
                }),
            ),
        ];
        for (expected, change) in cases {
            let mut j = job();
            change(&mut j);
            let why = j.validate().unwrap_err().0;
            assert!(why.contains(expected), "expected `{expected}`, got `{why}`");
        }
    }

    /// A cache reference is refused unless it names a tag (no digest) in the registry of an
    /// output's grant, within that grant's scopes: pull to import, push to export. A reference
    /// without its host resolves to Docker Hub, or to its first part when that looks like a host (a
    /// namespace such as `acme.io`), so a build would read and write its cache there. Control: a
    /// trusted build's references in its grant, and an untrusted build reading with a pull grant,
    /// pass. A space around the text, or a host not in lower case, is refused too, since a builder
    /// runs the text as it is (a check of the parsed copy would pass the three). Each refusal is
    /// the cache check's own.
    #[test]
    fn a_cache_reference_outside_the_builds_grants_is_refused() {
        const CACHE: &str = "registry.example.com/acme/shop/web/cache:main";
        let trusted = || {
            let mut j = job();
            j.outputs[0]
                .grant
                .scopes
                .push(RepoScope::push("acme/shop/web/cache"));
            j.cache.import = vec![CACHE.into()];
            j.cache.export = Some(CACHE.into());
            j
        };
        let untrusted = || {
            let mut j = job();
            j.outputs[0]
                .grant
                .scopes
                .push(RepoScope::pull("acme/shop/web/cache"));
            j.trust = Trust::Untrusted;
            j.cache.import = vec![CACHE.into()];
            j
        };
        assert_eq!(trusted().validate(), Ok(()), "control: trusted");
        assert_eq!(untrusted().validate(), Ok(()), "control: untrusted");
        let import = |text: &str| {
            let mut j = trusted();
            j.cache.import = vec![text.to_owned()];
            j
        };
        let mut writes_with_a_pull_grant = untrusted();
        writes_with_a_pull_grant.trust = Trust::Trusted;
        writes_with_a_pull_grant.cache.export = Some(CACHE.into());
        let mut reads_with_no_grant = job();
        reads_with_no_grant.cache.import = vec![CACHE.into()];
        let cases = [
            ("without its host", import("acme/shop/web/cache:main")),
            (
                "a namespace read as a host",
                import("acme.io/shop/web/cache:main"),
            ),
            (
                "another registry",
                import("other.example.com/acme/shop/web/cache:main"),
            ),
            (
                "another repository",
                import("registry.example.com/acme/other/cache:main"),
            ),
            ("no tag", import("registry.example.com/acme/shop/web/cache")),
            (
                "a digest",
                import(&format!("{CACHE}@sha256:{}", "0".repeat(64))),
            ),
            (
                "not a reference",
                import("registry.example.com/Acme//cache:main"),
            ),
            ("an export with a pull grant", writes_with_a_pull_grant),
            ("an import with no grant", reads_with_no_grant),
            // The text a builder runs is the text checked.
            ("a space before it", import(&format!(" {CACHE}"))),
            ("a space after it", import(&format!("{CACHE} "))),
            (
                "a host in upper case",
                import("Registry.Example.com/acme/shop/web/cache:main"),
            ),
        ];
        let refused: Vec<(&str, bool)> = cases
            .iter()
            .map(|(what, j)| {
                let refused = j
                    .validate()
                    .is_err_and(|e| e.0.contains("the cache reference"));
                (*what, refused)
            })
            .collect();
        assert_eq!(
            refused,
            cases
                .iter()
                .map(|(what, _)| (*what, true))
                .collect::<Vec<_>>(),
            "(the reference, refused)"
        );
    }
}
