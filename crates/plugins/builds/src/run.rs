//! `builds.run` (spec 032 / H11 decision 19): one build of one resource at one commit, from the
//! queue to image digests.
//!
//! ```text
//! admit → plan → schedule → build → attest → record
//!   a reusable build of the same inputs                       → done at plan (no builder runs)
//!   no builder, a failed build, a timeout, a source refused   → failed
//!   a person's cancel, at the next step boundary              → canceled
//! ```
//!
//! - **admit** holds the build while the workspace already has [`MAX_RUNNING`] builds admitted and
//!   not ended (admits take turns per workspace, so two at once never both take the last place).
//! - **plan** computes the fingerprint (decision 18) over the commit, the source's root directory
//!   and overlays, the build block, the build arguments and the platforms. A succeeded build of the
//!   same resource with the same fingerprint, signed, whose images retention has not deleted is
//!   **reused**: the build ends with its digests and `reused_from`, and no builder runs. `force`
//!   skips reuse; `no_cache` skips reuse and the caches. An untrusted build fails here, before
//!   any credential is leased or minted for it, when its images would go to a registry whose
//!   grants do not narrow the credential (`scoped_grants`: the built-in registry and `acr` do).
//! - **schedule** asks every executor for its builders and places the build (decisions 2 and 4).
//! - **build** composes the job — the checkout H08 leases, the build block, a push grant on the
//!   resource's repository and its cache repository, the cache to import and export (decision 17;
//!   an untrusted build imports only and never exports), the time limit (decision 20) and, on
//!   Ever-managed builders, the resource caps — and starts it once per step key. It then reads the
//!   events by cursor: lines are redacted (H09's redactor, over every secret value the job holds)
//!   and kept as head and rolling tail ([`crate::logs`]). A build past its time limit is stopped.
//! - **attest** signs each image with the workspace's key through the
//!   [`ImageSigners`](ever_one_build_api::ImageSigners) slot (decision 31), which reads the
//!   signature back and verifies it; the build keeps where it is (`signature_ref`) and the SBOM
//!   summary the builder reported (`sbom_summary`; an image without an SBOM fails the build).
//!   Only signed builds are reused, and a reuse keeps the signature and summary of the build it
//!   reuses.
//! - **record** stores the digests, frees the slot and remembers the builder.
//!
//! A `stack` build (decision 12) runs on no builder itself. Its plan reads the Compose file
//! through the resource's binding and starts one child build per distinct build context (two
//! services with the same context, Dockerfile, target and arguments share one: the same
//! fingerprint), each a `dockerfile` build of its context; a part whose fingerprint built before
//! is reused instead. Services without a build are pulled: their images are pinned to a digest
//! through the workspace's registry for their host (an image of a registry the workspace has no
//! connection for keeps its tag). When every part has ended, the stack's images are the parts'
//! images by process, and any failed part fails the stack. Each part signs its own image; the
//! stack's row carries no signature of its own.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_build_api::{
    Assignment, BuildEvent, BuildHandle, BuildJob, BuilderInfo, BuilderTier, BuiltImage, CacheSpec,
    Checkout, Choice, DetectSpec, ExecutorError, FailureReason, FingerprintInputs, GitAuth,
    ImageOutput, Limits, Need, Outcome, SbomSummary, Sensitive, SourceIdentity, Strategy, Trust,
    choose, fingerprint,
};
use ever_one_build_detect::analyze::STACK_FILES;
use ever_one_build_detect::stack;
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_image_registry_api::{Capabilities, Platform, Reference, RepoScope};
use ever_one_programs::{
    CANCEL, ChildOptions, Flow, Program, SignalSpec, Spec, Status, StepCx, StepError, StepResult,
};
use ever_one_resources_api::build::{BuildSettings, SecretsMode as BlockSecrets};
use ever_one_secrets_api::SecretValue;
use ever_one_secrets_api::redact::{
    Budget, MATCHES, Redactor, Room, Unbuilt, past_matches, unfiltered,
};
use ever_one_vcs_api::slots::{BuildSource, CheckoutSpec, Submodules};
use ever_one_vcs_api::source::CloneAuth;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::Deps;
use crate::logs;
use crate::store;
use crate::variables::BuildVariables;

/// The permission that cancels a build.
pub const CANCEL_PERMISSION: &str = "builds:create";
/// Builds a workspace runs at once (decision 20's default).
pub const MAX_RUNNING: i64 = 4;
/// How long a held or waiting build sleeps before it looks again.
const WAIT: Duration = Duration::from_secs(5);
/// How often a running build's events are read.
const POLL: Duration = Duration::from_secs(2);
/// How long a push grant lives: the longest a build may take, at most an hour.
const GRANT_TTL: Duration = Duration::from_hours(1);
/// How long past its limit a build may answer before the program stops it itself.
const TIMEOUT_GRACE_SECS: i64 = 60;
/// How many times a try of a build's start asks to be counted before its step fails: a try whose
/// count failed is taken for one a version before this one made, and its build's text is hidden.
const COUNT_TRIES: u32 = 3;
/// The pause between those asks.
const COUNT_PAUSE: Duration = Duration::from_millis(250);
/// The identity of what turns a Dockerfile into an image (decision 18's "builder-image digest"
/// until the node builder pins its image).
const DOCKERFILE_BUILDER: &str = "dockerfile/v1";
/// What builds a stack: its parts, from its Compose file.
const STACK_BUILDER: &str = "stack/v1";
/// The largest Compose file a stack reads.
const COMPOSE_MAX_BYTES: u64 = 256 * 1024;
/// How long a pull grant for pinning a stack's pulled image lives.
const PIN_TTL: Duration = Duration::from_mins(5);
/// Decision 20's caps for one build on an Ever-managed builder.
const MANAGED_CPUS: u32 = 4;
const MANAGED_MEMORY_MIB: u64 = 8 * 1024;
const MANAGED_SCRATCH_GIB: u32 = 50;
/// Where a build's machine time is metered (decision 34).
const METER_SOURCE: &str = "builds";

/// What a start asked of a run besides the commit.
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent switches of one start"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOptions {
    /// Build without the cache (and without reuse).
    #[serde(default)]
    pub no_cache: bool,
    /// Build even when a build of the same inputs exists.
    #[serde(default)]
    pub force: bool,
    /// An untrusted build (a fork's pull request): it imports the cache and never exports.
    #[serde(default)]
    pub untrusted: bool,
    /// Add `BuildKit`'s plain progress to the log.
    #[serde(default)]
    pub debug: bool,
}

/// The checked archive selected at start. Download credentials are never durable state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedUpload {
    /// The reviewed generation.
    pub generation: i64,
    /// Identity of the normalized, validated object.
    pub source: ever_one_vcs_api::UploadSource,
}

/// Where a build stands, between steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    /// `bld_<ULID>`.
    pub build: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The commit built, empty for an upload.
    pub commit: String,
    /// A pinned upload for archive builds. Absent for Git builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<PinnedUpload>,
    /// What the start asked.
    #[serde(default)]
    pub options: RunOptions,
    /// The time limit, in seconds (from the build block, at plan).
    #[serde(default)]
    pub timeout_secs: u32,
    /// The executor kind the build runs on, once scheduled.
    #[serde(default)]
    pub executor: Option<String>,
    /// The builder's tier, once scheduled.
    #[serde(default)]
    pub tier: Option<BuilderTier>,
    /// Where the scheduler placed it.
    #[serde(default)]
    pub assignment: Option<Assignment>,
    /// The executor's handle, once started.
    #[serde(default)]
    pub handle: Option<BuildHandle>,
    /// When the executor started it (Unix seconds).
    #[serde(default)]
    pub started_at: Option<i64>,
    /// The event cursor read so far.
    #[serde(default)]
    pub cursor: u64,
    /// The registry the images go to (its endpoint), once the job is composed.
    #[serde(default)]
    pub registry: Option<String>,
    /// The images made, `registry/repository@digest` by process (`""`: the resource's image).
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// The repositories the job pushes to (its outputs), which name the images it reports. Empty
    /// for a build that pushes nowhere (local mode).
    #[serde(default)]
    pub repositories: Vec<String>,
    /// How many starts of the build were counted when the start the builder answered was sent
    /// (`p_builds.builds.start_sends`): a process redacts the build's text only when it holds
    /// the job of every one ([`crate::Held`]). 0 for a build whose
    /// program began before starts were counted: its text is hidden.
    #[serde(default)]
    pub start_sends: u32,
    /// Why it failed.
    #[serde(default)]
    pub failure: Option<String>,
    /// A stack's part this build makes (it is a child of the stack's build).
    #[serde(default)]
    pub part: Option<StackPart>,
    /// A stack's build: the parts it started, once planned.
    #[serde(default)]
    pub parts: Vec<StartedPart>,
    /// A stack's build: it has planned its parts.
    #[serde(default)]
    pub stacked: bool,
    /// Where the signature of the build's image is, once signed (`attest`).
    #[serde(default)]
    pub signature: Option<String>,
    /// The image's SBOM in brief, as the builder reported it.
    #[serde(default)]
    pub sbom: Option<SbomSummary>,
    /// Local mode (decision 29): the architecture of the server it builds on, once scheduled.
    #[serde(default)]
    pub local_arch: Option<String>,
    /// The build block's strategy, once planned (its events name it, decision 35).
    #[serde(default)]
    pub strategy: Option<String>,
}

/// One build context of a stack, and the processes whose image it makes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackPart {
    /// The processes (Compose services) built from it.
    pub processes: Vec<String>,
    /// The build context, relative to the repository's root.
    pub context: String,
    /// The Dockerfile, relative to the repository's root.
    pub dockerfile: String,
    /// The stage to build, when one is named.
    #[serde(default)]
    pub target: Option<String>,
    /// The service's build arguments (over the build block's).
    #[serde(default)]
    pub args: BTreeMap<String, String>,
}

impl StackPart {
    /// The build block as this part builds: a `dockerfile` build of its context.
    fn settings(&self, block: &BuildSettings) -> BuildSettings {
        let mut out = block.clone();
        out.strategy = "dockerfile".into();
        out.context.clone_from(&self.context);
        out.dockerfile_path.clone_from(&self.dockerfile);
        out.target.clone_from(&self.target);
        out.build_args
            .extend(self.args.iter().map(|(k, v)| (k.clone(), v.clone())));
        out.commands = ever_one_resources_api::build::Commands::default();
        out.output_dir = None;
        out.spa = None;
        out.compose_file = None;
        out
    }

    /// The process the part's tags and cache are named after.
    fn first(&self) -> &str {
        self.processes.first().map_or("part", String::as_str)
    }
}

/// A part a stack's build started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedPart {
    /// The part's build.
    pub build: String,
    /// Its program.
    pub program: String,
    /// The processes it makes the image of.
    pub processes: Vec<String>,
}

impl RunState {
    /// A new run of `build`.
    #[must_use]
    pub fn new(
        build: &str,
        workspace: WorkspaceId,
        resource: &str,
        commit: &str,
        options: RunOptions,
    ) -> Self {
        Self {
            build: build.to_owned(),
            workspace,
            resource: resource.to_owned(),
            commit: commit.to_owned(),
            upload: None,
            options,
            timeout_secs: 0,
            executor: None,
            tier: None,
            assignment: None,
            handle: None,
            started_at: None,
            cursor: 0,
            registry: None,
            images: BTreeMap::new(),
            repositories: Vec::new(),
            start_sends: 0,
            failure: None,
            part: None,
            parts: Vec::new(),
            stacked: false,
            signature: None,
            sbom: None,
            local_arch: None,
            strategy: None,
        }
    }
}

/// The program.
pub struct Run {
    deps: Deps,
}

impl Run {
    pub(crate) const fn new(deps: Deps) -> Self {
        Self { deps }
    }
}

const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, CANCEL_PERMISSION)];

/// The refusal of an untrusted build whose images would go to `endpoint`, a registry whose grants
/// hand out a credential that opens what its account can: a grant that leaks out of the fork's
/// builder could write the images and the cache trusted builds read. It names the registries that
/// narrow a grant and where each provider's route is described.
fn untrusted_refusal(endpoint: &str) -> String {
    format!(
        "an untrusted build (a fork's change) is refused on {endpoint}: its grants hand out a \
         credential that opens what the registry's account can, not only this build's \
         repositories, so a grant that leaks out of the build could write the images and the \
         cache trusted builds read. Push untrusted builds to a registry that narrows each grant: \
         the built-in registry (provider `builtin`) or Azure Container Registry (provider `oci`, \
         flavour `acr`). docs/platform/builds.md, \"Untrusted builds and the registry\", gives \
         the route for each provider."
    )
}

/// Why an untrusted build in `workspace` would be refused before it runs: the builder's answer
/// to previews, which ask before they make an untrusted head's instances (spec 033). The rule
/// [`Run`]'s plan applies: a local installation (`registry: local`) pushes nowhere and refuses
/// nothing, and its push registry is not opened.
///
/// # Errors
/// The registry's lookup and unsealing (`push_registry_info`).
pub(crate) async fn refuses_untrusted(
    deps: &Deps,
    workspace: WorkspaceId,
) -> Result<Option<String>, OneError> {
    if deps.local {
        return Ok(None);
    }
    Ok(refusal_on(deps.push.push_registry_info(workspace).await?))
}

/// The refusal on the workspace's push registry (its endpoint and what it can): one whose grants
/// do not narrow. A workspace with none refuses nothing here; its builds fail `no-registry`.
fn refusal_on(registry: Option<(String, Capabilities)>) -> Option<String> {
    registry.and_then(|(endpoint, capabilities)| {
        (!capabilities.scoped_grants).then(|| untrusted_refusal(&endpoint))
    })
}

#[allow(clippy::unnecessary_wraps, reason = "steps return it as their result")]
fn fail(state: &mut RunState, why: impl Into<String>) -> StepResult {
    state.failure = Some(why.into());
    Ok(Flow::next("failed"))
}

fn event(state: &RunState, kind: &str, data: Value) -> PendingEvent {
    PendingEvent::new(store::topic(state.workspace), kind, data)
}

/// The topic event of an ended build (decision 35): `build.succeeded`, `build.failed` or
/// `build.canceled`, with its strategy, how long it ran (`duration_ms`, from its start on a
/// builder; 0 for a build reused from an identical one) and whether it was reused; `extra`
/// fields are added.
fn ended(
    state: &RunState,
    now: time::OffsetDateTime,
    status: &str,
    reused: bool,
    extra: &Value,
) -> PendingEvent {
    let kind = match status {
        "succeeded" => "build.succeeded",
        "canceled" => "build.canceled",
        _ => "build.failed",
    };
    let duration_ms = state.started_at.filter(|_| !reused).map_or(0, |started| {
        (now.unix_timestamp() - started).max(0).saturating_mul(1000)
    });
    let mut data = json!({
        "id": state.build, "resource_id": state.resource, "status": status,
        "strategy": state.strategy, "duration_ms": duration_ms, "reused": reused,
    });
    if let (Some(fields), Some(more)) = (data.as_object_mut(), extra.as_object()) {
        for (k, v) in more {
            fields.insert(k.clone(), v.clone());
        }
    }
    event(state, kind, data)
}

/// The architectures a list of platforms needs (`linux/arm64` → `arm64`).
fn arch_of(platforms: &[String]) -> Vec<String> {
    let mut out: Vec<String> = platforms
        .iter()
        .filter_map(|p| {
            p.parse::<Platform>()
                .ok()
                .map(|p| p.architecture().to_owned())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `path` (relative to the source's root directory `root`) relative to the repository's root,
/// `.` for the root itself: the build job's paths.
fn under(root: &str, path: &str) -> String {
    let clean = |p: &str| p.trim_matches('/').trim_start_matches("./").to_owned();
    let (root, path) = (clean(root), clean(path));
    let empty = |p: &str| p.is_empty() || p == ".";
    match (empty(&root), empty(&path)) {
        (true, true) => ".".to_owned(),
        (true, false) => path,
        (false, true) => root,
        (false, false) => format!("{root}/{path}"),
    }
}

/// A tie-break among equally loaded builders: spread by the build's id.
fn spread(build: &str, n: usize) -> usize {
    let sum: usize = build.bytes().map(usize::from).sum();
    sum % n.max(1)
}

/// The cache tag of a Git ref (`refs/heads/feature/x` → `feature-x`), a valid tag.
fn ref_label(git_ref: &str) -> String {
    let short = git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
        .unwrap_or(git_ref);
    tag_of(short)
}

/// A build's tags: `sha-<first 12 of the commit>` (with a stack part's process) and `bld-<id>`.
fn tags_for(build: &str, short: &str, part: Option<&str>) -> Vec<String> {
    let sha = match part {
        Some(p) => tag_of(&format!("sha-{short}-{p}")),
        None => format!("sha-{short}"),
    };
    vec![sha, format!("bld-{}", build.to_ascii_lowercase())]
}

/// `text` as a valid tag: other characters become `-`, at most 120 of them.
fn tag_of(text: &str) -> String {
    let mapped: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut out = mapped.trim_start_matches(['.', '-']).to_owned();
    out.truncate(120);
    if out.is_empty() {
        "default".into()
    } else {
        out
    }
}

/// The strategy a build block names (`dockerfile` unless it says `detect`, `static` or `stack`).
fn strategy_of(settings: &BuildSettings) -> Strategy {
    match settings.strategy.as_str() {
        "detect" => Strategy::Detect,
        "static" => Strategy::Static,
        "stack" => Strategy::Stack,
        "buildpacks" => Strategy::Buildpacks,
        _ => Strategy::Dockerfile,
    }
}

/// Local mode's builder (decision 29): the resource's own server, as the `node` executor offers
/// it. A resource not placed, placed on a pool, or on anything but a server that builds is
/// refused in words.
fn local_builder(
    placement: Option<&ever_one_resources_api::model::PlacementSpec>,
    builders: &[BuilderInfo],
) -> Result<BuilderInfo, String> {
    let Some(placement) = placement else {
        return Err(
            "local mode builds a resource on its own server: this one is placed nowhere yet".into(),
        );
    };
    if let Some(pool) = &placement.pool {
        return Err(format!(
            "local mode builds on one server only: the resource is placed on the pool `{pool}`, whose servers would each need the image (use a registry)"
        ));
    }
    builders
        .iter()
        .find(|b| b.id == placement.target && b.executor == "node")
        .cloned()
        .ok_or_else(|| {
            format!(
                "local mode builds on the resource's own server: `{}` is not a server that builds (a Kubernetes cluster or a platform target needs a registry; a server needs its agent's build capability)",
                placement.target
            )
        })
}

/// The name a local-mode image lives under in its server's engine.
fn local_name(workspace: WorkspaceId, resource: &str) -> String {
    format!(
        "{}/{}/{}",
        ever_one_build_api::LOCAL_REGISTRY,
        workspace.to_string().to_ascii_lowercase(),
        resource.to_ascii_lowercase().replace('_', "-")
    )
}

/// A `buildpacks` build's builder image: the resource's, else One's default (Q-H11-6).
fn cnb_builder(settings: &BuildSettings) -> String {
    settings
        .builder
        .clone()
        .unwrap_or_else(|| ever_one_build_api::DEFAULT_CNB_BUILDER.to_owned())
}

/// What a `detect` or `static` build tells its detector: the block's commands and site settings.
fn detect_for(settings: &BuildSettings) -> Option<DetectSpec> {
    matches!(strategy_of(settings), Strategy::Detect | Strategy::Static).then(|| DetectSpec {
        install: settings.commands.install.clone(),
        build: settings.commands.build.clone(),
        start: settings.commands.start.clone(),
        port: None,
        output_dir: settings.output_dir.clone(),
        spa: settings.spa,
    })
}

/// What a `buildpacks` build runs: its builder.
fn buildpacks_for(settings: &BuildSettings) -> Option<ever_one_build_api::BuildpacksSpec> {
    (strategy_of(settings) == Strategy::Buildpacks).then(|| ever_one_build_api::BuildpacksSpec {
        builder: cnb_builder(settings),
    })
}

/// What builds the image: the Dockerfile builder, the detector and its generator's revision, or
/// the buildpacks builder image (by digest).
fn builder_identity(strategy: Strategy, settings: &BuildSettings) -> String {
    match strategy {
        Strategy::Buildpacks => format!("buildpacks/{}", cnb_builder(settings)),
        Strategy::Detect => format!("detect/{}", ever_one_build_detect::generate::REVISION),
        Strategy::Static => format!(
            "static/{}/{}",
            ever_one_build_detect::generate::REVISION,
            ever_one_build_detect::generate::STATIC_IMAGE
        ),
        Strategy::Stack => STACK_BUILDER.into(),
        _ => DOCKERFILE_BUILDER.into(),
    }
}

/// Decision 16: the certificate authorities the registry's configuration names, by its host.
fn registry_cas(
    registry: &dyn ever_one_image_registry_api::ImageRegistry,
) -> BTreeMap<String, String> {
    registry
        .ca_bundle()
        .map(|pem| (registry.endpoint().to_owned(), pem))
        .into_iter()
        .collect()
}

enum Input {
    Git(CheckoutSpec),
    Upload(ever_one_vcs_api::UploadSource),
}

impl Input {
    fn git_ref(&self) -> &str {
        match self {
            Self::Git(spec) => &spec.git_ref,
            Self::Upload(_) => "",
        }
    }

    fn root(&self) -> &str {
        match self {
            Self::Git(spec) => &spec.root_dir,
            Self::Upload(_) => "",
        }
    }

    async fn checkout(&self, deps: &Deps, workspace: WorkspaceId) -> Result<Checkout, OneError> {
        Ok(match self {
            Self::Git(spec) => Checkout::Git {
                url: spec.credential.url.clone(),
                commit: spec.commit.clone(),
                depth: (spec.depth > 0).then_some(spec.depth),
                submodules: spec.submodules == Submodules::Recursive,
                lfs: spec.lfs,
                auth: git_auth(&spec.credential.auth),
            },
            Self::Upload(source) => Checkout::Upload {
                sha256: source.sha256.clone(),
                url: Sensitive::new(deps.checkout.upload_url(workspace, source).await?),
            },
        })
    }
}

/// The fingerprint of a build (decision 18), with the build's variables (decision 15).
fn fingerprint_of(input: &Input, settings: &BuildSettings, vars: &BuildVariables) -> String {
    let strategy = strategy_of(settings);
    let (source, overlays) = match input {
        Input::Git(spec) => {
            let overlays = if spec.overlays.is_empty() {
                Vec::new()
            } else {
                let text = serde_json::to_string(&spec.overlays).unwrap_or_default();
                vec![hex(&Sha256::digest(text.as_bytes()))]
            };
            (SourceIdentity::Commit(spec.commit.clone()), overlays)
        }
        Input::Upload(source) => (SourceIdentity::Upload(source.sha256.clone()), Vec::new()),
    };
    let options = json!({
        "dockerfile_path": settings.dockerfile_path,
        "context": settings.context,
        "target": settings.target,
        "secrets_mode": settings.secrets_mode,
        "commands": settings.commands,
        "output_dir": settings.output_dir,
        "spa": settings.spa,
    });
    fingerprint(&FingerprintInputs {
        source,
        root_dir: under(input.root(), ""),
        strategy,
        options,
        args: if vars.fingerprint_args.is_empty() {
            settings.build_args.clone()
        } else {
            vars.fingerprint_args.clone()
        },
        secrets_hmac: vars.fingerprint_secrets.clone(),
        overlays,
        platforms: settings
            .platforms_for(&[])
            .iter()
            .filter_map(|p| p.parse().ok())
            .collect(),
        builder: builder_identity(strategy, settings),
    })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn git_auth(auth: &CloneAuth) -> GitAuth {
    match auth {
        CloneAuth::None => GitAuth::None,
        CloneAuth::Header { name, value } => GitAuth::Header {
            name: name.clone(),
            value: Sensitive::new(value.clone()),
        },
        CloneAuth::SshKey {
            private,
            known_hosts,
        } => GitAuth::SshKey {
            private: Sensitive::new(private.clone()),
            known_hosts: known_hosts.clone(),
        },
    }
}

/// The registry cache a build imports and exports (decision 17), `cache_repository` in `registry`
/// (the grant's), each reference a [`Reference`] by tag, so it always names its registry: its own
/// ref's, and `main`'s (until H08 names the default branch); an untrusted build never exports,
/// `no_cache` neither. A stack's part keeps its own cache (`<label>-<process>`), so parts never
/// overwrite each other's.
fn cache_for(
    options: RunOptions,
    registry: &str,
    cache_repository: &str,
    label: &str,
    part: Option<&str>,
) -> Result<CacheSpec, ever_one_image_registry_api::NameError> {
    if options.no_cache {
        return Ok(CacheSpec::default());
    }
    let tagged = |l: &str| match part {
        Some(p) => tag_of(&format!("{l}-{p}")),
        None => l.to_owned(),
    };
    let at =
        |l: &str| Reference::by_tag(registry, cache_repository, &tagged(l)).map(|r| r.to_string());
    let own = at(label)?;
    let mut import = vec![own.clone()];
    if label != "main" {
        import.push(at("main")?);
    }
    Ok(CacheSpec {
        import,
        export: (!options.untrusted).then_some(own),
    })
}

/// Decision 34: the machine time of a build on an Ever-managed builder, from its start to `now`
/// (at least a second), as one `RunnerSeconds` event per build (`build:<bld>`, a replay is the
/// same event); `None` for a build on the workspace's own builders, whose time is their node's.
fn usage_of(
    state: &RunState,
    now: time::OffsetDateTime,
) -> Option<ever_one_billing_api::UsageEvent> {
    if state.tier != Some(BuilderTier::Managed) {
        return None;
    }
    let started = state.started_at?;
    Some(ever_one_billing_api::UsageEvent {
        id: format!("build:{}", state.build),
        workspace: state.workspace,
        meter: ever_one_billing_api::Meter::RunnerSeconds,
        quantity: (now.unix_timestamp() - started).max(1),
        at: now,
        source: METER_SOURCE.to_owned(),
        detail: Some(format!(
            "builder:{MANAGED_CPUS}cpu-{}gib",
            MANAGED_MEMORY_MIB / 1024
        )),
    })
}

/// The platforms a build makes: its local builder's architecture in local mode (decision 29),
/// else the build block's.
fn platforms_of(state: &RunState, settings: &BuildSettings) -> Vec<Platform> {
    match &state.local_arch {
        Some(arch) => vec![Platform::linux(arch)],
        None => settings
            .platforms_for(&[])
            .iter()
            .filter_map(|p| p.parse().ok())
            .collect(),
    }
}

/// The time limit, and decision 20's caps on an Ever-managed builder.
fn limits_for(state: &RunState) -> Limits {
    let mut limits = Limits {
        timeout_secs: state.timeout_secs.max(60),
        ..Limits::default()
    };
    if state.tier == Some(BuilderTier::Managed) {
        limits.cpus = Some(MANAGED_CPUS);
        limits.memory_mib = Some(MANAGED_MEMORY_MIB);
        limits.scratch_gib = Some(MANAGED_SCRATCH_GIB);
    }
    limits
}

/// How long a build's redactor may take to build before the build gets one that withholds every
/// line meanwhile: the deadline of one part of a step's filter in the
/// `flows` plugin, above a build at the budget (some 12 to 20 s for a job's plain values).
const REDACT_DEADLINE: Duration = Duration::from_secs(25);

/// Holds the job composed for start `start` of `build` ([`crate::Held`]), its redactor built off
/// the runtime's threads within `deadline`. Past it, one that withholds every line, saying so,
/// stands in until the real one lands ([`crate::reserve`], [`crate::land`]): the task that lands
/// it is returned. It is built within `workspace`'s share of the process's matcher builds,
/// waiting for room as long as it takes, since the build keeps it.
async fn hold_in_time(
    redactors: &Arc<Mutex<BTreeMap<String, crate::Held>>>,
    (workspace, build): (&str, &str),
    start: u32,
    values: &[(String, SecretValue)],
    deadline: Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    let (starts, all) =
        crate::reserve(redactors, build, start, values, Unbuilt::Deadline(deadline))?;
    let room = Room::of(workspace);
    let mut building =
        tokio::task::spawn_blocking(move || redactor_over(&room, &all, Budget::DEFAULT));
    if let Ok(redactor) = tokio::time::timeout(deadline, &mut building).await {
        crate::land(redactors, build, &starts, built(redactor));
        return None;
    }
    let (redactors, build) = (Arc::clone(redactors), build.to_owned());
    Some(tokio::spawn(async move {
        crate::land(&redactors, &build, &starts, built(building.await));
    }))
}

/// The redactor a blocking task built, or one that withholds every line when the task stopped.
fn built(redactor: Result<Redactor, tokio::task::JoinError>) -> Redactor {
    redactor.unwrap_or_else(|stopped| Redactor::withheld(Unbuilt::Matcher(stopped.to_string())))
}

/// What a page of `count` lines of `build` is kept as once the task that filtered it ended: what
/// it kept, or, when it stopped before it was done (a panic, or the runtime shutting down), one
/// marker that says so, and a warning in the server's log, which holds none of the lines.
fn page_kept(
    filtered: Result<Vec<String>, tokio::task::JoinError>,
    count: usize,
    build: &str,
) -> Vec<String> {
    filtered.unwrap_or_else(|stopped| {
        tracing::warn!(
            build,
            panicked = stopped.is_panic(),
            "builds: the task that filtered a page of a build's lines stopped; the page is withheld"
        );
        vec![unfiltered(count)]
    })
}

/// What a build keeps of a page of `lines` its builder printed, through its redactor: each line
/// redacted, or, when the redactor withholds (past its budget or its deadline), one marker for
/// the page. The page's lines share one
/// count of matches ([`MATCHES`]): the line that runs it out and the
/// rest of the page are one marker ([`past_matches`]), so a page of lines each just under the
/// count costs no more than one line at it.
fn kept(redactor: &Redactor, lines: &[String]) -> Vec<String> {
    if redactor.unbuilt().is_some() {
        return vec![redactor.redact("")];
    }
    let mut left = MATCHES;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let Some(line) = redactor.redact_within(line, &mut left) else {
            out.push(past_matches());
            break;
        };
        out.push(line);
    }
    out
}

/// A redactor over `values`, within `budget` (a build's is the secrets contract's default,
/// [`hold_in_time`]): past it, or when its matcher cannot be built, it withholds every line it is
/// given, saying so (spec 082 / H61). Built within `room`'s owner's share of the process's
/// matcher builds.
pub(crate) fn redactor_over(
    room: &Room,
    values: &[(String, SecretValue)],
    budget: Budget,
) -> Redactor {
    Redactor::within_for(
        room,
        values.iter().map(|(n, v)| (n.as_str(), v)),
        std::iter::empty(),
        std::iter::empty(),
        budget,
    )
}

/// A redactor over every secret value a job holds ([`job_values`]), within `budget`.
#[cfg(test)]
fn redactor_within(job: &BuildJob, budget: Budget) -> Redactor {
    redactor_over(
        &Room::of(job.workspace.to_string()),
        &job_values(job),
        budget,
    )
}

/// Every secret value a job holds, each with the name its marker shows.
fn job_values(job: &BuildJob) -> Vec<(String, SecretValue)> {
    let mut values: Vec<(String, SecretValue)> = Vec::new();
    if let Checkout::Upload { url, .. } = &job.checkout {
        values.push(("UPLOAD_URL".into(), SecretValue::new(url.expose())));
        if let Some((_, grant)) = url.expose().split_once("#one-upload=") {
            values.push(("UPLOAD_GRANT".into(), SecretValue::new(grant)));
        }
    }
    if let Checkout::Git { auth, .. } = &job.checkout {
        match auth {
            GitAuth::Header { value, .. } => {
                values.push(("CLONE_CREDENTIAL".into(), SecretValue::new(value.expose())));
                // A basic header is base64 of `user:token`: hide the token alone too.
                if let Some(token) = value
                    .expose()
                    .strip_prefix("Basic ")
                    .and_then(base64_decode)
                    .and_then(|plain| plain.split_once(':').map(|(_, t)| t.to_owned()))
                {
                    values.push(("CLONE_CREDENTIAL".into(), SecretValue::new(token)));
                }
            }
            GitAuth::SshKey { private, .. } => {
                values.push(("CLONE_KEY".into(), SecretValue::new(private.expose())));
            }
            GitAuth::None => {}
        }
    }
    for output in &job.outputs {
        values.push((
            "REGISTRY_GRANT".into(),
            SecretValue::new(output.grant.secret.expose()),
        ));
    }
    for (name, value) in &job.secrets {
        values.push((name.clone(), SecretValue::new(value.expose())));
    }
    values
}

/// Why a build's text is hidden ([`Run::keep_lines`], [`Run::said`]): a restart loses the
/// redactor, another server polling the build never had it (polls move between the servers of an
/// installation that runs several), and a server that composed one job
/// does not hold another composed elsewhere.
const NOT_HELD: &str = "this server does not hold the build's secret values (it restarted, or another server started the build)";

/// What a page of `n` lines the builder printed is kept as when this process holds no redactor
/// for the build ([`Run::keep_lines`]).
fn hidden(n: usize) -> String {
    let lines = if n == 1 { "line" } else { "lines" };
    format!("[{n} {lines} hidden: {NOT_HELD}]")
}

/// Names each reported image by the repository the job pushes to (`repositories`, its outputs),
/// never by the builder's words: an image in another is refused, so One neither keeps a builder's
/// text as a repository nor signs an image elsewhere. A build that pushes nowhere (local mode, or
/// one whose program began before the repositories were kept) keeps what the builder said.
fn own_repositories(repositories: &[String], images: &mut [BuiltImage]) -> Result<(), String> {
    if repositories.is_empty() {
        return Ok(());
    }
    for image in images.iter_mut() {
        let Some(ours) = repositories.iter().find(|r| **r == image.repository) else {
            return Err(
                "build-failed: the builder reported an image in a repository this build does not push to"
                    .to_owned(),
            );
        };
        image.repository.clone_from(ours);
    }
    Ok(())
}

/// Whether `text` reads as an SPDX licence expression, bounded: at most 128 bytes, ids of at most
/// 64 letters, digits, `.`, `+` and `-`, joined by `AND`, `OR` and `WITH`, parentheses balanced.
fn spdx_expression(text: &str) -> bool {
    if text.is_empty() || text.len() > 128 {
        return false;
    }
    let mut depth = 0_u32;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            _ => {}
        }
    }
    let operator = |w: &str| matches!(w, "AND" | "OR" | "WITH");
    let words: Vec<&str> = text
        .split([' ', '(', ')'])
        .filter(|w| !w.is_empty())
        .collect();
    depth == 0
        && words.iter().any(|w| !operator(w))
        && words.iter().all(|w| {
            operator(w)
                || (w.len() <= 64
                    && w.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-')))
        })
}

/// Whether every id of the SPDX licence expression `text` ([`spdx_expression`]) is on the SPDX
/// licence or exception list (the `spdx` crate's, list 3.29.0): a `LicenseRef-` or
/// `DocumentRef-` id, a token's shape and any other id a build makes up are not.
fn listed_ids_only(text: &str) -> bool {
    text.split([' ', '(', ')'])
        .filter(|w| !w.is_empty() && !matches!(*w, "AND" | "OR" | "WITH"))
        .all(|w| spdx::license_id(w).is_some() || spdx::exception_id(w).is_some())
}

/// What `count` answers, asked up to `tries` times, `pause` apart, while it fails: the count of a
/// try of a build's start, so that a database that did not answer
/// for a moment does not hide the build. The last failure when none answered.
async fn counted<F, Fut>(tries: u32, pause: Duration, mut count: F) -> Result<u32, OneError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<u32, OneError>>,
{
    let mut asked = 1;
    loop {
        match count().await {
            Err(_) if asked < tries => {
                asked += 1;
                tokio::time::sleep(pause).await;
            }
            answered => return answered,
        }
    }
}

/// The SBOM summary with each licence kept only when it reads as an SPDX licence expression
/// ([`spdx_expression`]) in which the build's redactor, when held, finds no secret value, and,
/// with none held, whose every id is on the SPDX lists ([`listed_ids_only`]); any other is counted
/// as `unknown`, two kept alike adding up. The licences come from the image, which the build's
/// own steps write, and a summary is reused by later builds of the same inputs
/// (`finish_reused`).
fn licences_kept(mut summary: SbomSummary, redactor: Option<&Redactor>) -> SbomSummary {
    // One that built nothing (past its budget or its deadline) redacts every licence into its
    // marker, so each would be `unknown`, `MIT` too, and reused so: it is taken as none held,
    // which keeps the listed SPDX ids, none of which holds a secret value.
    let redactor = redactor.filter(|r| r.unbuilt().is_none());
    let mut licences = BTreeMap::new();
    for (licence, count) in std::mem::take(&mut summary.licences) {
        let kept = spdx_expression(&licence)
            && match redactor {
                Some(r) => r.redact(&licence) == licence,
                None => listed_ids_only(&licence),
            };
        let key = if kept {
            licence
        } else {
            ever_one_build_api::sbom::UNKNOWN.to_owned()
        };
        *licences.entry(key).or_insert(0) += count;
    }
    summary.licences = licences;
    summary
}

/// What the builder said, through the build's redactor (`redactor`), or hidden when this
/// process holds none for it ([`Run::said`]).
fn said_by(redactor: Option<&Redactor>, message: &str) -> String {
    match redactor {
        Some(r) => r.redact(message),
        None => format!("[the builder's message is hidden: {NOT_HELD}]"),
    }
}

/// A builder's error `e` as One keeps it: its kind in One's words, and what the agent or the
/// cluster said through `said` (the build's redactor, [`Run::said`]).
fn error_said(e: &ExecutorError, said: impl Fn(&str) -> String) -> String {
    match e {
        ExecutorError::NotFound(s) => ExecutorError::NotFound(said(s)),
        ExecutorError::Invalid(s) => ExecutorError::Invalid(said(s)),
        ExecutorError::Busy(s) => ExecutorError::Busy(said(s)),
        ExecutorError::Unavailable(s) => ExecutorError::Unavailable(said(s)),
        ExecutorError::Unsupported(s) => ExecutorError::Unsupported(said(s)),
        ExecutorError::Failed(s) => ExecutorError::Failed(said(s)),
    }
    .to_string()
}

fn base64_decode(text: &str) -> Option<String> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
}

/// A builder's error, as [`error_said`] keeps it (`said`): an agent's or a cluster's text, which
/// One did not write and which may quote what the job holds. A
/// transient one's goes to the program's events.
fn executor_error(state: &mut RunState, e: &ExecutorError, said: String) -> StepResult {
    match e {
        ExecutorError::Busy(_) | ExecutorError::Unavailable(_) => Err(StepError::transient(said)),
        _ => fail(state, format!("build-failed: {said}")),
    }
}

impl Run {
    /// Lets the build in while its workspace has fewer than [`MAX_RUNNING`] builds admitted and
    /// not ended. A build counts from its admission, not only once a builder runs it (a few steps
    /// later), and the workspace's admits take turns (a lock held until the step's transaction
    /// commits), so two admits at the same time never both take the last place.
    async fn admit(&self, cx: &mut StepCx<'_>, state: &RunState) -> StepResult {
        let tx = cx.tx().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('p_builds.admit:' || $1))")
            .bind(state.workspace.to_string())
            .execute(&mut *tx)
            .await
            .map_err(store::pg)?;
        let running: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_builds.builds
              WHERE workspace_id = $1 AND id <> $2 AND strategy <> 'stack'
                AND (status IN ('running', 'pushing')
                     OR (status = 'queued' AND admitted_at IS NOT NULL))",
        )
        .bind(state.workspace.to_string())
        .bind(&state.build)
        .fetch_one(&mut *tx)
        .await
        .map_err(store::pg)?;
        if running >= MAX_RUNNING {
            return Ok(Flow::sleep(cx.now(), WAIT));
        }
        sqlx::query(
            "UPDATE p_builds.builds SET admitted_at = COALESCE(admitted_at, now()) WHERE id = $1",
        )
        .bind(&state.build)
        .execute(&mut *tx)
        .await
        .map_err(store::pg)?;
        Ok(Flow::next("plan"))
    }

    /// The build's variables from its resource's configuration (decision 15), secrets read only
    /// when `read_secrets`; or why the build cannot run.
    async fn variables(
        &self,
        state: &RunState,
        spec: &Input,
        settings: &BuildSettings,
        read_secrets: bool,
    ) -> Result<Result<BuildVariables, String>, OneError> {
        crate::variables::resolve(
            &self.deps,
            &crate::variables::Asking {
                workspace: state.workspace,
                resource: &state.resource,
                build: &state.build,
                commit: &state.commit,
                git_ref: spec.git_ref(),
            },
            &settings.build_args,
            read_secrets,
        )
        .await
    }

    /// The source's checkout and the build block, or why the build cannot run.
    async fn inputs(
        &self,
        state: &RunState,
    ) -> Result<Result<(Input, BuildSettings, String), String>, OneError> {
        let Some(resource) = self.deps.specs.get(&state.resource).await? else {
            return Ok(Err("the resource is gone".into()));
        };
        if resource.deleted {
            return Ok(Err("the resource is deleted".into()));
        }
        let settings = match BuildSettings::of(&resource.spec) {
            Ok(s) => match &state.part {
                Some(part) => part.settings(&s),
                None => s,
            },
            Err(why) => return Ok(Err(why)),
        };
        if let Some(why) = self.untrusted_refused(state, &resource.name).await? {
            return Ok(Err(why));
        }
        if let Some(upload) = &state.upload {
            if resource.generation != upload.generation
                || resource.spec["source"]["kind"] != "upload"
                || resource.spec["source"]["upload_id"] != upload.source.upload_id
            {
                return Ok(Err("the upload or resource changed during the build".into()));
            }
        } else if resource.spec["source"]["kind"] == "upload" {
            return Ok(Err("a Git build cannot switch to an upload".into()));
        }
        let source = match self
            .deps
            .checkout
            .build_source(
                state.workspace,
                &state.resource,
                state.upload.is_none().then_some(state.commit.as_str()),
            )
            .await
        {
            Ok(s) => s,
            Err(OneError::Invalid(why) | OneError::NotFound(why)) => {
                return Ok(Err(format!("source: {why}")));
            }
            Err(e) => return Err(e),
        };
        let spec = match (source, &state.upload) {
            (BuildSource::Git(spec), None) => Input::Git(spec),
            (BuildSource::Upload(source), Some(upload)) if source == upload.source => {
                Input::Upload(source)
            }
            (BuildSource::Inline(_), _) => return Ok(Err("inline builds are unsupported".into())),
            _ => return Ok(Err("the source changed while resolving the build".into())),
        };
        Ok(Ok((spec, settings, resource.name)))
    }

    /// Why an untrusted build may not run: its images would go to a registry whose grants do not
    /// narrow the credential. Asked before the source's clone
    /// credential is leased and before any grant is minted, so the build gets no credential, and
    /// again just before the grant (`push_parts`).
    async fn untrusted_refused(
        &self,
        state: &RunState,
        name: &str,
    ) -> Result<Option<String>, OneError> {
        if !state.options.untrusted || self.deps.local {
            return Ok(None);
        }
        let target = self
            .deps
            .push
            .push_target(state.workspace, &state.resource, name)
            .await?;
        Ok((!target.registry.capabilities().scoped_grants)
            .then(|| untrusted_refusal(target.registry.endpoint())))
    }

    /// A succeeded, signed build of the same inputs whose images retention has not deleted.
    async fn reusable(
        &self,
        state: &RunState,
        fp: &str,
    ) -> Result<Option<(String, Value)>, OneError> {
        let mut conn = self.deps.pool.acquire().await.map_err(store::pg)?;
        let trust = if state.options.untrusted {
            "untrusted"
        } else {
            "trusted"
        };
        let found = store::reusable(&mut conn, &state.resource, fp, &state.build, trust).await?;
        drop(conn);
        let Some((from, images)) =
            found.filter(|(_, images)| images.as_object().is_some_and(|m| !m.is_empty()))
        else {
            return Ok(None);
        };
        // Retention may have deleted them since (decision 30).
        let named: Vec<String> = images
            .as_object()
            .map(|m| {
                m.values()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if self.deps.push.retained(state.workspace, &named).await? {
            Ok(Some((from, images)))
        } else {
            Ok(None)
        }
    }

    /// A stack's plan (decision 12): the services of its Compose file that are processes of the
    /// stack, one part per fingerprint (services built alike share a build), the parts and
    /// pulled images it has already, and a child build for every other part.
    #[allow(
        clippy::too_many_lines,
        reason = "one plan from the Compose file to the started parts, read top to bottom"
    )]
    async fn stack(
        &self,
        cx: &mut StepCx<'_>,
        state: &mut RunState,
        spec: &CheckoutSpec,
        settings: &BuildSettings,
        fp: &str,
    ) -> StepResult {
        let Some(resource) = self.deps.specs.get(&state.resource).await? else {
            return fail(state, "the resource is gone");
        };
        let processes: Vec<String> = resource
            .spec
            .get("processes")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|p| p.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let (path, text) = match self.compose_file(state, spec, settings).await? {
            Ok(found) => found,
            Err(why) => return fail(state, why),
        };
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let services = match stack::services(&text, dir) {
            Ok(s) => s,
            Err(e) => return fail(state, format!("stack: {path}: {e}")),
        };
        let used: Vec<&stack::Service> = services
            .iter()
            .filter(|s| processes.contains(&s.name))
            .collect();
        if used.is_empty() {
            return fail(
                state,
                format!("stack: no service of {path} is a process of this stack"),
            );
        }
        let mut parts: BTreeMap<String, StackPart> = BTreeMap::new();
        for service in &used {
            let Some(b) = &service.build else { continue };
            let part = StackPart {
                processes: vec![service.name.clone()],
                context: b.context.clone(),
                dockerfile: b.dockerfile.clone(),
                target: b.target.clone(),
                args: b.args.clone(),
            };
            // One key per part within the stack: the variables are the same for every part.
            let key = fingerprint_of(
                &Input::Git(spec.clone()),
                &part.settings(settings),
                &BuildVariables::default(),
            );
            parts
                .entry(key)
                .and_modify(|p| p.processes.push(service.name.clone()))
                .or_insert(part);
        }
        let mut images = BTreeMap::new();
        for service in used.iter().filter(|s| s.build.is_none()) {
            let Some(image) = &service.image else {
                continue;
            };
            match self.pin(state.workspace, image).await {
                Ok(Some(pinned)) => {
                    images.insert(service.name.clone(), pinned);
                }
                Ok(None) => {}
                Err(why) => {
                    return fail(
                        state,
                        format!("stack: the image of `{}`: {why}", service.name),
                    );
                }
            }
        }
        let mut to_build = Vec::new();
        for (key, part) in parts {
            let reused = if state.options.force || state.options.no_cache {
                None
            } else {
                self.reusable(state, &key).await?
            };
            match reused
                .as_ref()
                .and_then(|(_, found)| found.get("").and_then(Value::as_str))
            {
                Some(image) => {
                    for p in &part.processes {
                        images.insert(p.clone(), image.to_owned());
                    }
                }
                None => to_build.push(part),
            }
        }
        state.images = images;
        let tx = cx.tx().await?;
        store::set_plan(&mut *tx, &state.build, fp, state.timeout_secs).await?;
        store::stack_running(&mut *tx, &state.build).await?;
        for part in to_build {
            let id = ever_one_resources_api::ids::new_id("bld");
            let tx = cx.tx().await?;
            store::insert(
                &mut *tx,
                &store::NewBuild {
                    id: &id,
                    workspace: state.workspace,
                    project_id: &resource.project_id,
                    environment_id: &resource.environment_id,
                    resource_id: &state.resource,
                    deployment_id: None,
                    request_key: None,
                    strategy: "dockerfile",
                    source: json!({ "kind": "git", "commit": state.commit, "ref": spec.git_ref }),
                    platforms: settings.platforms_for(&[]),
                    trigger: "stack",
                    created_by: None,
                    trust: if state.options.untrusted {
                        "untrusted"
                    } else {
                        "trusted"
                    },
                    force_rebuild: state.options.force,
                    no_cache: state.options.no_cache,
                    debug: state.options.debug,
                    parent_id: Some(&state.build),
                    processes: part.processes.clone(),
                },
            )
            .await?;
            let processes = part.processes.clone();
            let mut child = RunState::new(
                &id,
                state.workspace,
                &state.resource,
                &state.commit,
                state.options,
            );
            child.part = Some(part);
            let program = cx
                .start_child::<Self>(
                    Some(&state.resource),
                    &child,
                    ChildOptions {
                        handle_failure: true,
                    },
                )
                .await?;
            let tx = cx.tx().await?;
            store::set_program(&mut *tx, &id, program.as_str()).await?;
            cx.emit(event(
                state,
                "build.queued",
                json!({ "id": id, "resource_id": state.resource, "status": "queued",
                        "parent_id": state.build }),
            ));
            state.parts.push(StartedPart {
                build: id,
                program: program.to_string(),
                processes,
            });
        }
        state.stacked = true;
        let started: Vec<&str> = state.parts.iter().map(|p| p.build.as_str()).collect();
        cx.emit(event(
            state,
            "build.started",
            json!({ "id": state.build, "resource_id": state.resource, "status": "running",
                    "parts": started }),
        ));
        if state.parts.is_empty() {
            return Ok(Flow::next("record"));
        }
        Ok(Flow::WaitChildren)
    }

    /// The stack's Compose file, `(path from the repository's root, text)`, or why there is none.
    async fn compose_file(
        &self,
        state: &RunState,
        spec: &CheckoutSpec,
        settings: &BuildSettings,
    ) -> Result<Result<(String, String), String>, OneError> {
        let names: Vec<String> = match &settings.compose_file {
            Some(name) => vec![name.clone()],
            None => STACK_FILES.iter().map(|f| (*f).to_owned()).collect(),
        };
        for name in &names {
            let path = under(&spec.root_dir, name);
            let found = match self
                .deps
                .checkout
                .read_file(
                    state.workspace,
                    &state.resource,
                    &state.commit,
                    &path,
                    COMPOSE_MAX_BYTES,
                )
                .await
            {
                Ok(found) => found,
                Err(OneError::Invalid(why) | OneError::NotFound(why)) => {
                    return Ok(Err(format!("stack: {path}: {why}")));
                }
                Err(OneError::NotConfigured(why)) => {
                    return Ok(Err(format!("unsupported: {why}")));
                }
                Err(e) => return Err(e),
            };
            if let Some(bytes) = found {
                return Ok(String::from_utf8(bytes)
                    .map(|text| (path.clone(), text))
                    .map_err(|_| format!("stack: {path} is not UTF-8 text")));
            }
        }
        Ok(Err(format!(
            "stack: no Compose file ({}) in the source's root directory",
            names.join(", ")
        )))
    }

    /// `image` pinned to its digest through the workspace's registry for its host; `None` when the
    /// workspace has no registry there (the image is pulled by its tag).
    async fn pin(&self, workspace: WorkspaceId, image: &str) -> Result<Option<String>, String> {
        let reference: Reference = image
            .parse()
            .map_err(|e| format!("`{image}` is not an image reference ({e})"))?;
        if reference.digest().is_some() {
            return Ok(Some(reference.to_string()));
        }
        let Some(registry) = self
            .deps
            .readers
            .open_by_host(workspace, reference.registry())
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let grant = registry
            .pull_grant(reference.repository(), PIN_TTL)
            .await
            .map_err(|e| e.to_string())?;
        let resolved = registry
            .resolve(&grant, &reference)
            .await
            .map_err(|e| format!("`{image}`: {e}"))?;
        Ok(Some(reference.pinned(resolved.digest).to_string()))
    }

    /// The stack's images once its parts have ended: each part's image for its processes. Any
    /// part that did not succeed fails the stack.
    async fn gather(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let children = cx.children().await?;
        let mut failures = Vec::new();
        for part in state.parts.clone() {
            let names = part.processes.join(", ");
            let Some(child) = children.iter().find(|c| c.id.as_str() == part.program) else {
                failures.push(format!("{names} ({}): its program is gone", part.build));
                continue;
            };
            match child.status {
                Status::Running | Status::Waiting => return Ok(Flow::WaitChildren),
                Status::Succeeded => {
                    let outcome = child.outcome.clone().unwrap_or(Value::Null);
                    match outcome
                        .get("images")
                        .and_then(|i| i.get(""))
                        .and_then(Value::as_str)
                    {
                        Some(image) => {
                            for p in &part.processes {
                                state.images.insert(p.clone(), image.to_owned());
                            }
                        }
                        None => failures.push(format!(
                            "{names} ({}): {}",
                            part.build,
                            outcome
                                .get("error")
                                .and_then(Value::as_str)
                                .or_else(|| outcome.get("status").and_then(Value::as_str))
                                .unwrap_or("no image")
                        )),
                    }
                }
                Status::Failed | Status::Canceled => failures.push(format!(
                    "{names} ({}): {}",
                    part.build,
                    child
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "it did not finish".into())
                )),
            }
        }
        if failures.is_empty() {
            Ok(Flow::next("record"))
        } else {
            fail(
                state,
                format!("stack: the build of {}", failures.join("; ")),
            )
        }
    }

    /// Asks the stack's parts that still run to stop (the stack was canceled or failed).
    async fn stop_parts(&self, cx: &mut StepCx<'_>, state: &RunState) -> Result<(), StepError> {
        let children = cx.children().await?;
        for child in children
            .iter()
            .filter(|c| matches!(c.status, Status::Running | Status::Waiting))
        {
            if state.parts.iter().any(|p| p.program == child.id.as_str()) {
                cx.signal(&child.id, CANCEL).await?;
            }
        }
        Ok(())
    }

    async fn plan(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        if state.stacked {
            // Woken when the stack's parts have ended.
            return self.gather(cx, state).await;
        }
        let (spec, settings, _name) = match self.inputs(state).await? {
            Ok(inputs) => inputs,
            Err(why) => return fail(state, why),
        };
        let vars = match self.variables(state, &spec, &settings, false).await? {
            Ok(vars) => vars,
            Err(why) => return fail(state, why),
        };
        let fp = fingerprint_of(&spec, &settings, &vars);
        state.strategy = Some(settings.strategy.clone());
        state.timeout_secs = settings.timeout_minutes.saturating_mul(60);
        if state.part.is_none() && strategy_of(&settings) == Strategy::Stack {
            let Input::Git(git) = &spec else {
                return fail(state, "stack builds require a Git checkout");
            };
            return self.stack(cx, state, git, &settings, &fp).await;
        }
        let reuse = if state.options.force || state.options.no_cache {
            None
        } else {
            self.reusable(state, &fp).await?
        };
        let tx = cx.tx().await?;
        store::set_plan(&mut *tx, &state.build, &fp, state.timeout_secs).await?;
        let Some((from, images)) = reuse else {
            return Ok(Flow::next("schedule"));
        };
        if store::finish_reused(&mut *tx, &state.build, &from, &images).await? {
            cx.emit(ended(
                state,
                cx.now(),
                "succeeded",
                true,
                &json!({ "reused_from": from }),
            ));
        }
        state.images = serde_json::from_value(images).unwrap_or_default();
        Flow::done(&json!({ "build": state.build, "reused_from": from, "images": state.images }))
    }

    async fn schedule(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let Some(resource) = self.deps.specs.get(&state.resource).await? else {
            return fail(state, "the resource is gone");
        };
        let settings = match BuildSettings::of(&resource.spec) {
            Ok(s) => s,
            Err(why) => return fail(state, why),
        };
        let (mut builders, unreachable) = self.deps.executors.builders(state.workspace).await;
        for (kind, e) in &unreachable {
            tracing::warn!(executor = %kind, error = %e, build = %state.build,
                "builds: an executor did not list its builders");
        }
        if self.deps.local {
            match local_builder(resource.placement.as_ref(), &builders) {
                Ok(own) => {
                    state.local_arch = own.arch.first().cloned();
                    builders = vec![own];
                }
                Err(why) => return fail(state, why),
            }
        }
        let ids: Vec<String> = builders.iter().map(|b| b.id.clone()).collect();
        let platforms = match &state.local_arch {
            Some(arch) => vec![format!("linux/{arch}")],
            None => settings.platforms_for(&[]),
        };
        let arch = arch_of(&platforms);
        let tx = cx.tx().await?;
        let used = store::used_slots(&mut *tx, &ids).await?;
        let affinity = store::affinity(&mut *tx, &state.resource).await?;
        let target = resource.placement.as_ref().map(|p| p.target.clone());
        let need = Need {
            arch: &arch,
            placement: self.deps.placement,
            target: target.as_deref(),
            affinity: affinity.as_deref(),
            untrusted: state.options.untrusted,
        };
        match choose(&builders, &used, &need, |n| spread(&state.build, n)) {
            Choice::Run { builder, slot } => {
                // An Ever-managed builder is metered machine time: its start asks the plan.
                if builder.tier == BuilderTier::Managed {
                    match self
                        .deps
                        .gates
                        .check(state.workspace, ever_one_billing_api::GatedWork::TaskStart)
                        .await
                    {
                        Ok(()) => {}
                        Err(e @ OneError::Forbidden(_)) => {
                            return fail(state, format!("billing: {e}"));
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                if !store::claim(&mut *tx, &builder.id, slot, &state.build).await? {
                    // Another build took the slot between the look and the claim.
                    return Ok(Flow::sleep(cx.now(), Duration::from_secs(1)));
                }
                state.executor = Some(builder.executor.clone());
                state.tier = Some(builder.tier);
                state.assignment = Some(Assignment {
                    builder: Some(builder.id.clone()),
                    slot,
                    target_fallback: builder.tier == BuilderTier::Target,
                });
                Ok(Flow::next("build"))
            }
            Choice::Wait { .. } => Ok(Flow::sleep(cx.now(), WAIT)),
            Choice::NoBuilder(why) => fail(state, why),
        }
    }

    /// The job of this build: the source's checkout, the build block, the caches, a push grant.
    /// Where a build pushes: the workspace's push target, a grant for its repository and cache,
    /// and the cache to import and export; `Err` why an untrusted build may not push there.
    async fn push_parts(
        &self,
        state: &RunState,
        name: &str,
        label: &str,
        part: Option<&str>,
    ) -> Result<
        Result<
            (
                ever_one_image_registry_api::PushTarget,
                ever_one_image_registry_api::RegistryGrant,
                CacheSpec,
            ),
            String,
        >,
        OneError,
    > {
        let target = self
            .deps
            .push
            .push_target(state.workspace, &state.resource, name)
            .await?;
        // The target is resolved again here, and the workspace's push registry may have changed
        // since `inputs` asked: an untrusted build is refused on the registry it is about to be
        // granted on, whose grants must narrow too.
        if state.options.untrusted && !target.registry.capabilities().scoped_grants {
            return Ok(Err(untrusted_refusal(target.registry.endpoint())));
        }
        let cache_repository = format!("{}/cache", target.repository);
        // The grant opens the cache for push only for a trusted build that keeps cache: for pull
        // for an untrusted one, not at all for a `no_cache` one, so a grant that leaks from a
        // fork's build cannot write the cache trusted builds read.
        let mut scopes = vec![RepoScope::push(target.repository.clone())];
        if !state.options.no_cache {
            scopes.push(if state.options.untrusted {
                RepoScope::pull(cache_repository.clone())
            } else {
                RepoScope::push(cache_repository.clone())
            });
        }
        let grant = target
            .registry
            .grant(&scopes, GRANT_TTL)
            .await
            .map_err(OneError::from)?;
        // The cache is named in the grant's registry, as the image is (the step names it
        // `<registry>/<repository>:<tag>`). A reference without its host resolves to Docker Hub,
        // or to its first part when that looks like a host (a namespace such as `acme.io`), and
        // the cache was read from and written to there. The grant's scopes
        // stay repositories within its registry.
        let cache = cache_for(
            state.options,
            &grant.registry,
            &cache_repository,
            label,
            part,
        )
        .map_err(OneError::internal)?;
        Ok(Ok((target, grant, cache)))
    }

    async fn job(&self, state: &RunState) -> Result<Result<(BuildJob, String), String>, OneError> {
        let (spec, settings, name) = match self.inputs(state).await? {
            Ok(inputs) => inputs,
            Err(why) => return Ok(Err(why)),
        };
        let label = ref_label(spec.git_ref());
        let part = state.part.as_ref().map(StackPart::first);
        let revision = state
            .upload
            .as_ref()
            .map_or(&state.commit, |u| &u.source.sha256);
        let short: String = revision.chars().take(12).collect();
        // Local mode (decision 29): no registry, no grant, no cache; the image stays on the server.
        let pushed = if self.deps.local {
            None
        } else {
            match self.push_parts(state, &name, &label, part).await? {
                Ok(parts) => Some(parts),
                Err(why) => return Ok(Err(why)),
            }
        };
        let limits = limits_for(state);
        let platforms = platforms_of(state, &settings);
        let endpoint = pushed.as_ref().map_or_else(
            || ever_one_build_api::LOCAL_REGISTRY.to_owned(),
            |(target, _, _)| target.registry.endpoint().to_owned(),
        );
        let registry_cas = pushed
            .as_ref()
            .map(|(target, _, _)| registry_cas(target.registry.as_ref()))
            .unwrap_or_default();
        let cache = pushed
            .as_ref()
            .map(|(_, _, cache)| cache.clone())
            .unwrap_or_default();
        let outputs: Vec<ImageOutput> = pushed
            .map(|(target, grant, _)| ImageOutput {
                repository: target.repository.clone(),
                tags: tags_for(&state.build, &short, part),
                grant,
            })
            .into_iter()
            .collect();
        let vars = match self.variables(state, &spec, &settings, true).await? {
            Ok(vars) => vars,
            Err(why) => return Ok(Err(why)),
        };
        Ok(Ok((
            BuildJob {
                build_id: state.build.clone(),
                workspace: state.workspace,
                strategy: strategy_of(&settings),
                checkout: spec.checkout(&self.deps, state.workspace).await?,
                root_dir: under(spec.root(), ""),
                // A part's paths are the Compose file's, from the repository's root already.
                context: match &state.part {
                    Some(p) => under("", &p.context),
                    None => under(spec.root(), &settings.context),
                },
                dockerfile: match &state.part {
                    Some(p) => Some(under("", &p.dockerfile)),
                    None => (strategy_of(&settings) == Strategy::Dockerfile)
                        .then(|| under(spec.root(), &settings.dockerfile_path)),
                },
                dockerfile_inline: None,
                detect: detect_for(&settings),
                buildpacks: buildpacks_for(&settings),
                target: settings.target.clone(),
                args: vars.args,
                secrets: vars.secrets,
                secrets_mode: match settings.secrets_mode {
                    BlockSecrets::Mount => ever_one_build_api::SecretsMode::Mount,
                    BlockSecrets::Rewrite => ever_one_build_api::SecretsMode::Rewrite,
                },
                platforms,
                cache,
                outputs,
                local: self.deps.local.then(|| ever_one_build_api::LocalOutput {
                    name: local_name(state.workspace, &state.resource),
                }),
                attest: ever_one_build_api::Attest::default(),
                limits,
                trust: if state.options.untrusted {
                    Trust::Untrusted
                } else {
                    Trust::Trusted
                },
                no_cache: state.options.no_cache,
                debug: state.options.debug,
                registry_cas,
            },
            endpoint,
        )))
    }

    /// Redacts and keeps the `lines` the builder printed ([`Self::keep_said`]). With no redactor
    /// for the build in this process, the lines are hidden, saying how many ([`hidden`]), never
    /// kept as they came: the redactors live in the memory of the process that composed the
    /// build's jobs (a restart since loses them, another server never had them, and a start that
    /// ran again there holds none: [`crate::Held`]), and the secret values the job holds are never
    /// stored, nor can
    /// they be read again (a job composed again would hold another push grant and clone token than
    /// the build does).
    async fn keep_lines(
        &self,
        cx: &mut StepCx<'_>,
        state: &RunState,
        lines: Vec<String>,
    ) -> Result<(), StepError> {
        if lines.is_empty() {
            return Ok(());
        }
        let count = lines.len();
        let redacted: Vec<String> = match self.deps.redactor(&state.build, state.start_sends) {
            // Matching a page takes up to a count of matches: off the
            // runtime's threads.
            Some(r) => page_kept(
                tokio::task::spawn_blocking(move || kept(&r, &lines)).await,
                count,
                &state.build,
            ),
            None => vec![hidden(count)],
        };
        self.keep_said(cx, state, &redacted).await
    }

    /// The message the builder gave for the build's failure, through the build's redactor as its
    /// lines go ([`Self::keep_lines`]), hidden when this process holds none: it is kept on the
    /// build, in its `build.failed` event and its program's outcome.
    fn said(&self, state: &RunState, message: &str) -> String {
        said_by(
            self.deps
                .redactor(&state.build, state.start_sends)
                .as_deref(),
            message,
        )
    }

    /// Keeps `lines` as they are: One's own words, which hold no secret value, or the builder's
    /// as [`Self::keep_lines`] redacted them. The head goes to the `logs` plugin now.
    async fn keep_said(
        &self,
        cx: &mut StepCx<'_>,
        state: &RunState,
        lines: &[String],
    ) -> Result<(), StepError> {
        if lines.is_empty() {
            return Ok(());
        }
        let tx = cx.tx().await?;
        store::append_log(&mut *tx, &state.build, lines).await?;
        let head = logs::keep(&mut *tx, &state.build, lines).await?;
        crate::forward::send(
            &self.deps,
            state.workspace,
            &state.resource,
            &state.build,
            head,
            false,
        )
        .await;
        Ok(())
    }

    /// Composes the job and starts it on the executor (once per step key).
    async fn start_build(
        &self,
        cx: &mut StepCx<'_>,
        state: &mut RunState,
        kind: &str,
        executor: &dyn ever_one_build_api::BuildExecutor,
    ) -> StepResult {
        // Each try is counted before it composes the job, in its own transaction, so a try that
        // failed composing it, or before its start was counted, is known to this version. A count
        // that fails is tried again a few times.
        let tries = counted(COUNT_TRIES, COUNT_PAUSE, || {
            store::build_tries(&self.deps.pool, &state.build)
        })
        .await?;
        let (job, endpoint) = match self.job(state).await? {
            Ok(composed) => composed,
            Err(why) => return fail(state, why),
        };
        // Each start is counted before the call, in its own transaction, and the build's text is
        // redacted only where the job of every start counted is held. A start counted at a try that
        // follows tries this version did not count may follow a start that a version before this
        // one sent and never counted, whatever its own number: it holds nothing, so the build's
        // text is hidden.
        let start = store::start_sends(&self.deps.pool, &state.build).await?;
        if tries >= cx.attempt() {
            hold_in_time(
                &self.deps.redactors,
                (&state.workspace.to_string(), &state.build),
                start,
                &job_values(&job),
                REDACT_DEADLINE,
            )
            .await;
        }
        state.start_sends = start;
        state.registry = Some(endpoint);
        state.repositories = job.outputs.iter().map(|o| o.repository.clone()).collect();
        let assignment = state.assignment.clone().unwrap_or_default();
        let handle = match executor
            .start(job, &assignment, &cx.idempotency_key())
            .await
        {
            Ok(h) => h,
            Err(e) => {
                let said = error_said(&e, |text| self.said(state, text));
                return executor_error(state, &e, said);
            }
        };
        let tx = cx.tx().await?;
        store::started(&mut *tx, &state.build, kind, &handle.id).await?;
        cx.emit(event(
            state,
            "build.started",
            json!({
                "id": state.build, "resource_id": state.resource, "status": "running",
                "target_fallback": assignment.target_fallback,
            }),
        ));
        state.handle = Some(handle);
        state.started_at = Some(cx.now().unix_timestamp());
        if assignment.target_fallback {
            self.keep_said(
                cx,
                state,
                &[
                "# warning: no builder was free for this workspace; the build runs on the resource's own target, capped to half its CPU and memory".into(),
                ],
            )
            .await?;
        }
        Ok(Flow::sleep(cx.now(), POLL))
    }

    async fn build(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let Some(kind) = state.executor.clone() else {
            return Ok(Flow::next("schedule"));
        };
        let Some(executor) = self.deps.executors.get(&kind) else {
            return fail(
                state,
                format!("no-builder: the `{kind}` builder is not part of this installation"),
            );
        };
        let Some(handle) = state.handle.clone() else {
            return self.start_build(cx, state, &kind, executor.as_ref()).await;
        };
        let page = match executor.events(&handle, state.cursor).await {
            Ok(p) => p,
            Err(e) => {
                let said = error_said(&e, |text| self.said(state, text));
                return executor_error(state, &e, said);
            }
        };
        let mut lines = Vec::new();
        for e in &page.events {
            match &e.event {
                BuildEvent::Log { line, .. } => lines.push(line.clone()),
                BuildEvent::Step { name, status, .. } => {
                    lines.push(format!(
                        "# {name}: {}",
                        serde_json::to_value(status)?.as_str().unwrap_or("")
                    ));
                }
                BuildEvent::Pushed {
                    repository, digest, ..
                } => {
                    lines.push(format!("# pushed {repository}@{digest}"));
                }
                BuildEvent::Finished { .. } => {}
            }
        }
        state.cursor = page.next;
        self.keep_lines(cx, state, lines).await?;
        let minutes = state.timeout_secs / 60;
        if page.finished.is_some() {
            self.meter(cx, state).await?;
        }
        match page.finished {
            None => {
                let started = state
                    .started_at
                    .unwrap_or_else(|| cx.now().unix_timestamp());
                let limit = i64::from(state.timeout_secs.max(60)) + TIMEOUT_GRACE_SECS;
                if cx.now().unix_timestamp() - started > limit {
                    self.meter(cx, state).await?;
                    return fail(
                        state,
                        format!("timeout: the build ran past its limit of {minutes} minutes"),
                    );
                }
                Ok(Flow::sleep(cx.now(), POLL))
            }
            Some(Outcome::Succeeded { images }) => self.succeeded(state, images),
            Some(Outcome::Failed { reason, message }) => {
                let said = self.said(state, &message);
                let kind = match reason {
                    FailureReason::SecretLeak => "secret-leak",
                    _ => "build-failed",
                };
                fail(state, format!("{kind}: {said}"))
            }
            Some(Outcome::Canceled) => Ok(Flow::next("canceled")),
            Some(Outcome::TimedOut) => fail(
                state,
                format!("timeout: the build ran past its limit of {minutes} minutes"),
            ),
        }
    }

    /// The images a build that succeeded reports, named by the job's repositories
    /// ([`own_repositories`]), each with its SBOM, whose licences are kept as its lines are.
    fn succeeded(&self, state: &mut RunState, mut images: Vec<BuiltImage>) -> StepResult {
        if let Err(why) = own_repositories(&state.repositories, &mut images) {
            return fail(state, why);
        }
        // Every image carries its SBOM (decision 32, A-H11-13); a local-mode image has none (a
        // `docker` export carries no attestation, decision 29).
        if let Some(bare) = images.iter().find(|i| i.sbom.is_none() && !self.deps.local) {
            return fail(
                state,
                format!(
                    "attest: the builder attached no SBOM to {}",
                    bare.repository
                ),
            );
        }
        state.sbom = images.first().and_then(|i| i.sbom.clone()).map(|sbom| {
            licences_kept(
                sbom,
                self.deps
                    .redactor(&state.build, state.start_sends)
                    .as_deref(),
            )
        });
        let registry = state.registry.clone().unwrap_or_default();
        for (i, image) in images.iter().enumerate() {
            let reference =
                Reference::by_digest(&registry, &image.repository, image.digest.clone())
                    .map_or_else(
                        |_| format!("{registry}/{}@{}", image.repository, image.digest),
                        |r| r.to_string(),
                    );
            let key = if i == 0 {
                String::new()
            } else {
                image.repository.clone()
            };
            state.images.insert(key, reference);
        }
        Ok(Flow::next("attest"))
    }

    /// Records the build's machine time when it ran on an Ever-managed builder (decision 34).
    async fn meter(&self, cx: &StepCx<'_>, state: &RunState) -> Result<(), StepError> {
        if let Some(event) = usage_of(state, cx.now()) {
            self.deps.metering.record(event).await?;
        }
        Ok(())
    }

    /// The tail and the marker go to the `logs` plugin; the redactor is dropped.
    async fn close_log(&self, cx: &mut StepCx<'_>, state: &RunState) -> Result<(), StepError> {
        let tx = cx.tx().await?;
        let rest = logs::rest(&mut *tx, &state.build).await?;
        crate::forward::send(
            &self.deps,
            state.workspace,
            &state.resource,
            &state.build,
            rest,
            true,
        )
        .await;
        self.deps.forget_redactor(&state.build);
        Ok(())
    }

    /// Signs the images the build pushed with the workspace's key (decision 31): the signer
    /// stores each signature beside its image, reads it back and verifies it, so a build is
    /// recorded only once its images are signed (spec 020's rule). The SBOM summary the builder
    /// reported is kept with the signature (decision 32).
    async fn attest(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        if self.deps.local {
            // Local mode (decision 29): no registry holds a signature; the image is the server's.
            self.keep_said(
                cx,
                state,
                &["# local mode: the image stays in its server's engine; it is not signed, so an environment that requires signatures refuses it".into()],
            )
            .await?;
            return Ok(Flow::next("record"));
        }
        let mut images: Vec<&String> = state.images.values().collect();
        images.dedup();
        let mut signatures = Vec::new();
        for image in images {
            let reference: Reference = match image.parse() {
                Ok(reference) => reference,
                Err(e) => return fail(state, format!("signing: {image}: {e}")),
            };
            match self
                .deps
                .signers
                .sign(state.workspace, &reference, &state.build)
                .await
            {
                Ok(signed) => signatures.push(signed.signature),
                Err(e @ (OneError::NotConfigured(_) | OneError::Invalid(_))) => {
                    return fail(state, e.to_string());
                }
                Err(e) => return Err(e.into()),
            }
        }
        state.signature = signatures.into_iter().next();
        let sbom = state.sbom.as_ref().map(serde_json::to_value).transpose()?;
        let tx = cx.tx().await?;
        store::set_attestations(
            &mut *tx,
            &state.build,
            state.signature.as_deref(),
            sbom.as_ref(),
        )
        .await?;
        Ok(Flow::next("record"))
    }

    async fn record(&self, cx: &mut StepCx<'_>, state: &RunState) -> StepResult {
        self.close_log(cx, state).await?;
        let images = serde_json::to_value(&state.images)?;
        let tx = cx.tx().await?;
        let ended = store::finish(&mut *tx, &state.build, "succeeded", Some(&images), None).await?;
        store::release(&mut *tx, &state.build).await?;
        if let Some(builder) = state.assignment.as_ref().and_then(|a| a.builder.as_deref()) {
            store::set_affinity(&mut *tx, &state.resource, builder).await?;
        }
        if ended {
            cx.emit(self::ended(state, cx.now(), "succeeded", false, &json!({})));
        }
        Flow::done(&json!({ "build": state.build, "images": state.images }))
    }

    async fn end(&self, cx: &mut StepCx<'_>, state: &RunState, status: &str) -> StepResult {
        if !state.parts.is_empty() {
            self.stop_parts(cx, state).await?;
        }
        if let (Some(handle), Some(kind)) = (&state.handle, &state.executor)
            && let Some(executor) = self.deps.executors.get(kind)
            && let Err(e) = executor.cancel(handle).await
        {
            // What the builder said goes through the build's redactor here too.
            let said = error_said(&e, |text| self.said(state, text));
            tracing::warn!(build = %state.build, error = %said, "builds: the builder did not stop");
        }
        self.close_log(cx, state).await?;
        let tx = cx.tx().await?;
        let ended = store::finish(
            &mut *tx,
            &state.build,
            status,
            None,
            state.failure.as_deref(),
        )
        .await?;
        store::release(&mut *tx, &state.build).await?;
        if ended {
            cx.emit(self::ended(
                state,
                cx.now(),
                status,
                false,
                &json!({ "error": state.failure }),
            ));
        }
        Flow::done(&json!({ "build": state.build, "status": status, "error": state.failure }))
    }
}

#[async_trait]
impl Program for Run {
    const KIND: &'static str = "builds.run";
    type State = RunState;

    fn spec(&self) -> Spec {
        Spec {
            start: "admit",
            signals: SIGNALS,
            on_cancel: Some("canceled"),
            on_fail: Some("failed"),
            deadline: Some(Duration::from_hours(3)),
            hard_deadline: Some(Duration::from_hours(6)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        match cx.label() {
            "admit" => self.admit(cx, state).await,
            "plan" => self.plan(cx, state).await,
            "schedule" => self.schedule(cx, state).await,
            "build" => self.build(cx, state).await,
            "attest" => self.attest(cx, state).await,
            "record" => self.record(cx, state).await,
            "canceled" => self.end(cx, state, "canceled").await,
            "failed" => {
                if state.failure.is_none() {
                    state.failure = Some("the build did not finish".into());
                }
                self.end(cx, state, "failed").await
            }
            other => Err(StepError::permanent(format!(
                "builds.run has no step `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_build_api::{BuildJob, GitAuth, Sensitive};

    #[test]
    fn uploaded_content_and_static_settings_define_the_cache_key() {
        let key = |id: &str, digest: &str, spa: bool| {
            let settings = BuildSettings {
                strategy: "static".into(),
                output_dir: Some("public".into()),
                spa: Some(spa),
                ..BuildSettings::default()
            };
            let input = super::Input::Upload(ever_one_vcs_api::UploadSource {
                resource_id: "res_test".to_owned(),
                upload_id: id.to_owned(),
                sha256: digest.to_owned(),
                size_bytes: 4096,
                entries: 4,
            });
            super::fingerprint_of(&input, &settings, &super::BuildVariables::default())
        };
        let first = key("upl_one", "abc", true);
        assert_eq!(first, key("upl_two", "abc", true));
        assert_ne!(first, key("upl_one", "abc", false));
        assert_ne!(first, key("upl_one", "def", true));
    }

    use ever_one_build_api::Strategy;
    use ever_one_resources_api::build::BuildSettings;

    use super::{
        Budget, COUNT_TRIES, RunOptions, StackPart, arch_of, builder_identity, cache_for,
        cnb_builder, counted, error_said, hold_in_time, job_values, kept, licences_kept,
        local_builder, local_name, own_repositories, page_kept, redactor_within, ref_label,
        refusal_on, said_by, spread, strategy_of, tag_of, tags_for, under, usage_of,
    };
    use ever_one_build_api::{BuiltImage, ExecutorError, SbomSummary};
    use ever_one_core::OneError;
    use ever_one_image_registry_api::Capabilities;
    use ever_one_secrets_api::SecretValue;
    use ever_one_secrets_api::redact::{Redactor, Unbuilt};
    use std::collections::BTreeMap;
    use std::fmt::Write as _;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A job holding `secrets` build secrets of `bytes` bytes each.
    fn job_holding(secrets: usize, bytes: usize) -> BuildJob {
        let mut job: BuildJob = serde_json::from_value(serde_json::json!({
            "build_id": "bld_1", "workspace": "01J8ZQ4V0R6YJ5Q3K2M1N0P9AB", "strategy": "dockerfile",
            "checkout": { "kind": "git", "url": "https://git.example.com/a/b", "commit": "0123456789abcdef0123456789abcdef01234567" },
            "platforms": ["linux/amd64"], "outputs": []
        }))
        .expect("a job");
        for n in 0..secrets {
            let mut value = format!("build-secret-{n:02}-q8w3e5");
            while value.len() < bytes {
                let len = value.len();
                let _ = write!(value, "-{n:02}x{len}");
            }
            job.secrets
                .insert(format!("TOKEN_{n:02}"), Sensitive::new(value));
        }
        job
    }

    /// A build's redactor is built off the runtime's threads within a
    /// deadline, as a step's filter is; past it, the build holds one that withholds every line,
    /// saying so, until the real one lands. Built on the runtime's thread, it would stall every
    /// task on it for as long as it took (some 12 to 20 s at the budget). Controls: the real one
    /// lands and hides the secret; within the deadline, the real one at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_builds_redactor_past_its_deadline_withholds_until_it_lands() {
        let job = job_holding(64, 4 << 10);
        let secret = job.secrets.get("TOKEN_07").expect("a secret").expose();
        let line = format!("pushing with {secret} done");
        let held = Arc::new(Mutex::new(BTreeMap::new()));
        let redactor = |build: &str| crate::held_redactor(&held, build, 1).expect("held");
        let later = hold_in_time(
            &held,
            ("ws_1", "bld_1"),
            1,
            &job_values(&job),
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            redactor("bld_1").unbuilt(),
            Some(&Unbuilt::Deadline(Duration::ZERO)),
            "past the deadline, it withholds meanwhile"
        );
        later.expect("its build goes on").await.expect("landed");
        let real = redactor("bld_1");
        assert!(
            real.unbuilt().is_none() && !real.redact(&line).contains("build-secret-07"),
            "control: the real one lands"
        );
        let later = hold_in_time(
            &held,
            ("ws_1", "bld_2"),
            1,
            &job_values(&job),
            Duration::from_mins(5),
        )
        .await;
        assert!(
            redactor("bld_2").unbuilt().is_none() && later.is_none(),
            "control: within the deadline, the real one"
        );
    }

    /// A build's redactor is built within its workspace's share of
    /// the process's matcher builds: its bytes are counted under the workspace. Before this test,
    /// one built under another owner or none passed every test. Control: it is built.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_builds_redactor_is_counted_under_its_workspace() {
        let job = job_holding(64, 4 << 10);
        let held = Arc::new(Mutex::new(BTreeMap::new()));
        let later = hold_in_time(
            &held,
            ("ws_r4n2_builds", "bld_r4n2"),
            1,
            &job_values(&job),
            Duration::from_mins(5),
        )
        .await;
        let counted = ever_one_secrets_api::redact::admitted("ws_r4n2_builds");
        assert!(
            counted >= ever_one_secrets_api::redact::SMALL_BUILD_BYTES,
            "(bytes counted under the workspace: {counted})"
        );
        let built = crate::held_redactor(&held, "bld_r4n2", 1);
        assert!(
            later.is_none() && built.is_some_and(|r| r.unbuilt().is_none()),
            "control: it is built"
        );
    }

    /// The builder's answer to previews (spec 033): an untrusted build is refused on a push
    /// registry whose grants do not narrow, naming it; not on one that narrows, nor where the
    /// workspace has none (its builds fail `no-registry`).
    #[test]
    fn an_untrusted_build_is_refused_only_on_a_registry_whose_grants_do_not_narrow() {
        let can = |scoped_grants| Capabilities {
            scoped_grants,
            ..Capabilities::default()
        };
        let refused = refusal_on(Some(("registry.standing.test".into(), can(false))));
        assert!(
            refused
                .as_deref()
                .is_some_and(|why| why.contains("registry.standing.test")),
            "{refused:?}"
        );
        assert_eq!(
            (
                refusal_on(Some(("registry.narrow.test".into(), can(true)))),
                refusal_on(None)
            ),
            (None, None)
        );
    }

    /// Past its budget, a build keeps one marker for each page its
    /// builder printed, not one per line (10,000 lines kept 10,000 markers). Control: within the
    /// budget, each line is kept, redacted.
    #[test]
    fn a_build_past_its_budget_keeps_one_marker_a_page() {
        let job = job_holding(20, 0);
        let page = vec![
            "pushing with build-secret-07-q8w3e5 done".to_owned(),
            "# build: done".to_owned(),
            "# pushed registry.example.com/a/b@sha256:0123".to_owned(),
        ];
        let past = redactor_within(
            &job,
            Budget {
                bytes: 2_048,
                patterns: 1 << 20,
            },
        );
        let why = past.unbuilt().map(ToString::to_string).unwrap_or_default();
        assert_eq!(kept(&past, &page), vec![format!("[text withheld: {why}]")]);
        let within = redactor_within(&job, Budget::DEFAULT);
        assert_eq!(
            kept(&within, &page)[0],
            "pushing with [redacted:TOKEN_07] done",
            "control"
        );
    }

    /// A page whose filtering task stopped (here, a panic) is
    /// withheld, saying so. Control: a page filtered is kept as filtered.
    #[tokio::test]
    async fn a_page_whose_filter_stopped_is_withheld_saying_so() {
        let stopped =
            tokio::task::spawn_blocking(|| -> Vec<String> { panic!("the filter stopped") }).await;
        assert_eq!(
            page_kept(stopped, 3, "bld_1"),
            vec![ever_one_secrets_api::redact::unfiltered(3)]
        );
        assert_eq!(
            page_kept(Ok(vec!["a".to_owned()]), 1, "bld_1"),
            vec!["a".to_owned()],
            "control"
        );
    }

    /// The lines of a builder page share one count of matches. Three
    /// lines of 5,000 `a` against nested build secrets (`a`×8 … `a`×200) meet some 945,000 each,
    /// under the count alone: the first is hidden, the second runs the count out, and it and the
    /// third are one marker. With a count per line, the page would be looked through in full and
    /// kept as three hidden lines. Control: a page of one such line is hidden.
    #[test]
    fn a_page_of_lines_near_the_count_stops_at_it_and_withholds_the_rest() {
        let nested: Vec<(String, SecretValue)> = (8..=200)
            .map(|n| (format!("A{n}"), SecretValue::new("a".repeat(n))))
            .collect();
        let redactor = Redactor::new(nested.iter().map(|(name, value)| (name.as_str(), value)));
        let line = "a".repeat(5000);
        let page = vec![line.clone(), line.clone(), line];
        assert_eq!(
            kept(&redactor, &page),
            vec![
                "[redacted:A200]".to_owned(),
                ever_one_secrets_api::redact::past_matches(),
            ]
        );
        assert_eq!(
            kept(&redactor, &page[..1]),
            vec!["[redacted:A200]".to_owned()],
            "control"
        );
    }

    /// A reported image is named by the repository the job pushes to,
    /// never by the builder's words, and one in another repository is refused, so One neither
    /// keeps a builder's text as a repository nor signs an image there. Controls: an image in the
    /// job's repository is kept, and a build that pushes
    /// nowhere (local mode) keeps what the builder said.
    #[test]
    fn a_reported_image_outside_the_jobs_repositories_is_refused() {
        let image = |repository: &str| -> BuiltImage {
            serde_json::from_value(serde_json::json!({
                "repository": repository, "platforms": ["linux/amd64"], "tags": [],
                "digest": format!("sha256:{}", "a".repeat(64)),
            }))
            .expect("an image")
        };
        let ours = vec!["registry.example.com/ws/web".to_owned()];
        let mut reported = vec![
            image("registry.example.com/ws/web"),
            image("registry.example.com/other/app"),
        ];
        assert!(
            own_repositories(&ours, &mut reported).is_err_and(|why| !why.contains("other/app")),
            "an image elsewhere is refused, in One's words"
        );
        let mut reported = vec![image("registry.example.com/ws/web")];
        assert_eq!(
            own_repositories(&ours, &mut reported).map(|()| reported[0].repository.clone()),
            Ok(ours[0].clone()),
            "control: in the job's repository"
        );
        let mut local = vec![image("ever.local/ws/web")];
        assert!(
            own_repositories(&[], &mut local).is_ok(),
            "control: a build that pushes nowhere"
        );
    }

    /// An SBOM's licences are kept only as SPDX expressions in
    /// which the build's redactor finds no secret value; any other is counted as `unknown`, and
    /// with no redactor held the listed SPDX ones are still kept (below). Control: an SPDX
    /// expression of several ids, and one with `WITH`, are kept.
    #[test]
    fn an_sboms_licences_are_kept_as_spdx_or_unknown() {
        let summary: SbomSummary = serde_json::from_value(serde_json::json!({
            "format": "spdx-json", "packages": 9,
            "licences": {
                "MIT": 2, "secret-a-9q4z": 1, "(Apache-2.0 OR MIT)": 1,
                "GPL-2.0-only WITH Classpath-exception-2.0": 1, "see: the file": 1,
                "a; b": 1, "(MIT": 1,
            },
        }))
        .expect("a summary");
        let mut summary = summary;
        summary.licences.insert("x".repeat(65), 1);
        let value = SecretValue::new("secret-a-9q4z");
        let redactor = Redactor::new([("V", &value)]);
        let kept = |redactor| {
            serde_json::to_value(licences_kept(summary.clone(), redactor)).expect("json")
        };
        let spdx = serde_json::json!({
            "MIT": 2, "(Apache-2.0 OR MIT)": 1, "GPL-2.0-only WITH Classpath-exception-2.0": 1,
        });
        let mut held = spdx.clone();
        held["unknown"] = serde_json::json!(5);
        assert_eq!(
            kept(Some(&redactor))["licences"],
            held,
            "held: the secret one unknown"
        );
        let mut none = spdx;
        none["unknown"] = serde_json::json!(5);
        assert_eq!(
            kept(None)["licences"],
            none,
            "none held: listed SPDX kept, the rest unknown"
        );
        assert_eq!(kept(None)["packages"], 9, "control");
        // One held that built nothing (past its budget or its
        // deadline) is taken as none held. Redacted through it, every licence would be its marker:
        // all 8 `unknown`.
        let unbuilt = Redactor::withheld(Unbuilt::Deadline(Duration::from_secs(25)));
        assert_eq!(
            kept(Some(&unbuilt))["licences"],
            none,
            "held, built nothing: as none held"
        );
    }

    /// With no redactor held, an SBOM's licence is kept only when
    /// every id in it is on the SPDX licence or exception list; a token's shape (40 hex digits, a
    /// UUID) and `LicenseRef-` ids count as `unknown`, one beside a listed id too: kept by its
    /// shape alone, a token would be reused by later builds. Control: `MIT OR Apache-2.0`, a later
    /// version (`GPL-2.0+`) and an exception are kept.
    #[test]
    fn with_no_redactor_held_only_listed_licence_ids_are_kept() {
        let summary: SbomSummary = serde_json::from_value(serde_json::json!({
            "format": "spdx-json", "packages": 6,
            "licences": {
                "0123456789abcdef0123456789abcdef01234567": 1,
                "123e4567-e89b-12d3-a456-426614174000": 1,
                "LicenseRef-x": 1, "MIT OR LicenseRef-y": 1,
                "MIT OR Apache-2.0": 2, "GPL-2.0+": 1, "Apache-2.0 WITH LLVM-exception": 1,
            },
        }))
        .expect("a summary");
        assert_eq!(
            serde_json::to_value(licences_kept(summary, None)).expect("json")["licences"],
            serde_json::json!({
                "MIT OR Apache-2.0": 2, "GPL-2.0+": 1, "Apache-2.0 WITH LLVM-exception": 1,
                "unknown": 4,
            })
        );
    }

    /// A try's count that fails is asked again, up to three times,
    /// before the step fails; a try whose count failed is taken for one a version before this one
    /// made, and hides the build. Control: three failures in a row fail the count, after three
    /// asks.
    #[tokio::test]
    async fn a_tries_count_that_failed_is_asked_again_a_few_times() {
        let blip = || OneError::Upstream {
            service: "postgres".into(),
            message: "the connection was reset".into(),
        };
        for (failures, answer, asks) in [
            (0, Some(1), 1),
            (1, Some(2), 2),
            (2, Some(3), 3),
            (3, None, 3),
            (5, None, 3),
        ] {
            let asked = std::cell::Cell::new(0_u32);
            let got = counted(COUNT_TRIES, std::time::Duration::ZERO, || {
                asked.set(asked.get() + 1);
                let n = asked.get();
                async move { if n <= failures { Err(blip()) } else { Ok(n) } }
            })
            .await;
            assert_eq!(
                (got.ok(), asked.get()),
                (answer, asks),
                "(the count, the asks) after {failures} failures"
            );
        }
    }

    /// A builder's error keeps its kind in One's words; only what the
    /// agent or the cluster said goes through the build's redactor, or is hidden with none held.
    /// Control: held, the words are kept redacted.
    #[test]
    fn a_builders_error_keeps_its_kind_when_its_words_are_hidden() {
        let e = ExecutorError::Unavailable("the cluster refused token-5q8w".into());
        let hidden = error_said(&e, |text| said_by(None, text));
        assert!(
            hidden.starts_with("the builder is unavailable: [the builder's message is hidden")
                && !hidden.contains("token-5q8w"),
            "{hidden}"
        );
        let value = SecretValue::new("token-5q8w");
        let redactor = Redactor::new([("T", &value)]);
        assert_eq!(
            error_said(&e, |text| said_by(Some(&redactor), text)),
            "the builder is unavailable: the cluster refused [redacted:T]",
            "control"
        );
    }

    /// Decision 12: a stack's part is a `dockerfile` build of its context, its service's
    /// arguments over the block's, with a cache of its own.
    #[test]
    fn a_stacks_part_builds_its_context_with_a_cache_of_its_own() {
        let block = BuildSettings {
            strategy: "stack".into(),
            build_args: [("A".into(), "1".into()), ("B".into(), "block".into())].into(),
            compose_file: Some("deploy/compose.yaml".into()),
            ..BuildSettings::default()
        };
        let part = StackPart {
            processes: vec!["web".into(), "jobs".into()],
            context: "web".into(),
            dockerfile: "web/Dockerfile".into(),
            target: Some("run".into()),
            args: [("B".into(), "service".into())].into(),
        };
        let s = part.settings(&block);
        assert_eq!(strategy_of(&s), Strategy::Dockerfile);
        assert_eq!(
            (
                s.context.as_str(),
                s.dockerfile_path.as_str(),
                s.target.as_deref()
            ),
            ("web", "web/Dockerfile", Some("run"))
        );
        assert_eq!(
            (s.build_args["A"].as_str(), s.build_args["B"].as_str()),
            ("1", "service")
        );
        assert_eq!(s.compose_file, None);
        let cache = cache_for(
            RunOptions::default(),
            "reg.test",
            "acme/shop/cache",
            "feature-x",
            Some(part.first()),
        )
        .expect("a cache");
        assert_eq!(
            cache.import,
            [
                "reg.test/acme/shop/cache:feature-x-web",
                "reg.test/acme/shop/cache:main-web"
            ]
        );
        assert_eq!(
            cache.export.as_deref(),
            Some("reg.test/acme/shop/cache:feature-x-web")
        );
        let plain =
            cache_for(RunOptions::default(), "reg.test", "c", "main", None).expect("a cache");
        assert_eq!(plain.import, ["reg.test/c:main"]);
        // The references always name a registry: none, or a path, is no
        // registry, and no cache is made.
        for registry in ["", "reg.test/acme"] {
            assert!(
                cache_for(
                    RunOptions::default(),
                    registry,
                    "acme/shop/cache",
                    "main",
                    None
                )
                .is_err(),
                "{registry}"
            );
        }
        assert_eq!(tag_of("sha-abc/web job"), "sha-abc-web-job");
        assert_eq!(
            tags_for("bld_01J", "abc", Some(part.first())),
            ["sha-abc-web", "bld-bld_01j"]
        );
        assert_eq!(tags_for("bld_01J", "abc", None)[0], "sha-abc");
    }

    #[test]
    fn job_paths_are_relative_to_the_repository_root() {
        assert_eq!(under("", ""), ".");
        assert_eq!(under("", "Dockerfile"), "Dockerfile");
        assert_eq!(under("apps/web", ""), "apps/web");
        assert_eq!(
            under("/apps/web/", "docker/web.Dockerfile"),
            "apps/web/docker/web.Dockerfile"
        );
        assert_eq!(under(".", "./src"), "src");
    }

    #[test]
    fn platforms_name_their_architectures_once() {
        assert_eq!(
            arch_of(&[
                "linux/arm64".into(),
                "linux/amd64".into(),
                "linux/arm64".into()
            ]),
            ["amd64", "arm64"]
        );
        assert!(spread("bld_01J", 3) < 3);
        assert_eq!(spread("x", 0), 0);
    }

    /// Decision 10: a `buildpacks` block runs a builder's lifecycle, One's pinned default unless
    /// it names its own, and the builder image is what builds (a new one builds again).
    /// Decision 34, A-H11-14: one `RunnerSeconds` event per build on an Ever-managed builder,
    /// its id the build's; none on the workspace's own builders, nor before it started.
    #[test]
    fn a_managed_build_is_machine_time_and_a_workspaces_own_is_not() {
        use ever_one_build_api::BuilderTier;
        let mut state = super::RunState::new(
            "bld_01JM",
            ever_one_core::WorkspaceId::new(),
            "res_web",
            "0123456789abcdef0123456789abcdef01234567",
            RunOptions::default(),
        );
        let now = time::OffsetDateTime::now_utc();
        state.tier = Some(BuilderTier::Managed);
        assert!(usage_of(&state, now).is_none(), "not started yet");
        state.started_at = Some(now.unix_timestamp() - 95);
        let event = usage_of(&state, now).unwrap();
        assert_eq!(event.id, "build:bld_01JM");
        assert_eq!(event.meter, ever_one_billing_api::Meter::RunnerSeconds);
        assert_eq!(event.quantity, 95);
        assert_eq!(event.source, "builds");
        assert_eq!(event.detail.as_deref(), Some("builder:4cpu-8gib"));
        assert_eq!(event.workspace, state.workspace);
        state.started_at = Some(now.unix_timestamp());
        assert_eq!(
            usage_of(&state, now).unwrap().quantity,
            1,
            "at least a second"
        );
        for byo in [BuilderTier::Node, BuilderTier::Cluster, BuilderTier::Target] {
            state.tier = Some(byo);
            assert!(usage_of(&state, now).is_none(), "{byo:?}");
        }
    }

    /// Decision 29: local mode builds on the resource's own server, through the `node` executor,
    /// and refuses a resource placed nowhere, on a pool, or on anything else.
    #[test]
    fn local_mode_builds_on_the_resources_own_server_only() {
        use ever_one_build_api::{BuilderInfo, BuilderTier};
        use ever_one_resources_api::model::PlacementSpec;
        let builder = |id: &str, executor: &str| BuilderInfo {
            id: id.into(),
            executor: executor.into(),
            tier: BuilderTier::Target,
            arch: vec!["arm64".into()],
            slots: 1,
            isolated: false,
        };
        let builders = vec![
            builder("tgt_server", "node"),
            builder("tgt_cluster", "kubernetes"),
            builder("tgt_other", "node"),
        ];
        let on = |target: &str, pool: Option<&str>| PlacementSpec {
            target: target.into(),
            pool: pool.map(str::to_owned),
            constraints: serde_json::Value::Null,
        };
        let own = local_builder(Some(&on("tgt_server", None)), &builders).unwrap();
        assert_eq!(own.id, "tgt_server");
        assert!(
            local_builder(None, &builders)
                .unwrap_err()
                .contains("placed nowhere")
        );
        assert!(
            local_builder(Some(&on("tgt_server", Some("pool_a"))), &builders)
                .unwrap_err()
                .contains("pool `pool_a`")
        );
        for target in ["tgt_cluster", "tgt_platform"] {
            let why = local_builder(Some(&on(target, None)), &builders).unwrap_err();
            assert!(why.contains("needs a registry"), "{why}");
        }
        let ws = ever_one_core::WorkspaceId::new();
        let name = local_name(ws, "res_Web");
        assert!(name.starts_with("ever.local/"));
        assert!(name.ends_with("/res-web"), "{name}");
        assert_eq!(name, name.to_ascii_lowercase());
    }

    #[test]
    fn a_buildpacks_block_names_its_builder_or_gets_the_default() {
        let mut s = BuildSettings {
            strategy: "buildpacks".into(),
            ..BuildSettings::default()
        };
        assert_eq!(strategy_of(&s), Strategy::Buildpacks);
        assert_eq!(cnb_builder(&s), ever_one_build_api::DEFAULT_CNB_BUILDER);
        let default = builder_identity(Strategy::Buildpacks, &s);
        assert!(default.starts_with("buildpacks/docker.io/paketobuildpacks/"));
        s.builder = Some(format!("ghcr.io/acme/builder@sha256:{}", "c".repeat(64)));
        assert_eq!(cnb_builder(&s), s.builder.clone().unwrap());
        assert_ne!(builder_identity(Strategy::Buildpacks, &s), default);
        assert_eq!(
            builder_identity(Strategy::Dockerfile, &s),
            builder_identity(Strategy::Dockerfile, &BuildSettings::default())
        );
    }

    #[test]
    fn a_ref_names_its_cache_tag() {
        assert_eq!(ref_label("refs/heads/main"), "main");
        assert_eq!(ref_label("refs/heads/feature/new ui"), "feature-new-ui");
        assert_eq!(ref_label("refs/tags/v1.2.0"), "v1.2.0");
        assert_eq!(ref_label("refs/heads/.hidden"), "hidden");
        assert_eq!(ref_label(""), "default");
    }

    #[test]
    fn the_redactor_hides_the_clone_credential_and_its_token() {
        // `x-access-token:tok_0123456789abcdef` in base64.
        let header = "Basic eC1hY2Nlc3MtdG9rZW46dG9rXzAxMjM0NTY3ODlhYmNkZWY=";
        let mut job: BuildJob = serde_json::from_value(serde_json::json!({
            "build_id": "bld_1", "workspace": "01J8ZQ4V0R6YJ5Q3K2M1N0P9AB", "strategy": "dockerfile",
            "checkout": { "kind": "git", "url": "https://git.test/a/b", "commit": "0123456789abcdef0123456789abcdef01234567" },
            "platforms": ["linux/amd64"], "outputs": []
        }))
        .expect("a job");
        if let ever_one_build_api::Checkout::Git { auth, .. } = &mut job.checkout {
            *auth = GitAuth::Header {
                name: "Authorization".into(),
                value: Sensitive::new(header),
            };
        }
        job.secrets
            .insert("NPM_TOKEN".into(), Sensitive::new("npm_secret_value_42"));
        let r = redactor_within(&job, Budget::DEFAULT);
        let out = r.redact(&format!(
            "auth {header} token tok_0123456789abcdef npm npm_secret_value_42"
        ));
        assert!(!out.contains("tok_0123456789abcdef"), "{out}");
        assert!(!out.contains("npm_secret_value_42"), "{out}");
        assert!(!out.contains(header), "{out}");
    }

    /// Spec 082 / H61: a job whose secret values pass the redactor's budget gets one
    /// that builds nothing and withholds every line of the build's log, saying so, never in plain
    /// text. Control: within the budget, the same line is
    /// kept, redacted.
    #[test]
    fn a_jobs_secrets_past_the_budget_withhold_its_log_lines() {
        let mut job: BuildJob = serde_json::from_value(serde_json::json!({
            "build_id": "bld_1", "workspace": "01J8ZQ4V0R6YJ5Q3K2M1N0P9AB", "strategy": "dockerfile",
            "checkout": { "kind": "git", "url": "https://git.example.com/a/b", "commit": "0123456789abcdef0123456789abcdef01234567" },
            "platforms": ["linux/amd64"], "outputs": []
        }))
        .expect("a job");
        for n in 0..20 {
            job.secrets.insert(
                format!("TOKEN_{n:02}"),
                Sensitive::new(format!("build-secret-{n:02}-q8w3e5")),
            );
        }
        let line = "pushing with build-secret-07-q8w3e5 done";
        let within = redactor_within(&job, Budget::DEFAULT).redact(line);
        assert_eq!(within, "pushing with [redacted:TOKEN_07] done", "control");
        let budget = Budget {
            bytes: 2_048,
            patterns: 1 << 20,
        };
        let past = redactor_within(&job, budget);
        let Some(Unbuilt::Budget {
            bytes, patterns, ..
        }) = past.unbuilt()
        else {
            panic!("past the budget");
        };
        assert_eq!(
            past.redact(line),
            format!(
                "[text withheld: the secret values pass the filter's budget (2048 bytes of \
                 patterns, or 1048576 patterns; {bytes} bytes in {patterns} patterns counted)]"
            )
        );
    }
}
