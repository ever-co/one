//! The node desired state (spec 026 / H05 decisions 4–7): what `apply` carries, how the agent names
//! and labels what it creates, and what `observe` answers.
//!
//! - **Full state, not a diff** (decision 6): `apply` carries every process placed on the node.
//!   The agent computes its own plan against the engine, so a retry is idempotent and an offline
//!   reconcile needs nothing more.
//! - **Scopes**: a state may cover only some workloads ([`NodeState::scope`], one
//!   [`scope_key`] per resource in an environment): every process of those, and nothing of the
//!   others is touched. The `node` adapter applies one workload this way, so two workloads on the
//!   same node never overwrite each other.
//! - **Generations** (decision 7): an `apply` older than the last one applied (to a scope it
//!   covers) is refused.
//! - **Labels** (decision 4): everything the agent creates carries `ever.managed=true` and the
//!   `ever.*` keys naming its workspace, project, environment, resource, process, release and
//!   replica. The agent acts only on managed objects.
//! - **Names** (decision 5): a container is `ever-<resource>-<process>-<replica>-<definition>`,
//!   where the definition is the process's template hash (or its release, without one): a new
//!   definition is a new container, a new replica count is not. A network is
//!   `ever-<project>-<environment>`, one per project-environment, isolated from the others.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The label every object the agent creates carries.
pub const MANAGED: &str = "ever.managed";
/// The `ever.*` label keys.
pub const LABEL_WORKSPACE: &str = "ever.workspace";
/// See [`LABEL_WORKSPACE`].
pub const LABEL_PROJECT: &str = "ever.project";
/// See [`LABEL_WORKSPACE`].
pub const LABEL_ENVIRONMENT: &str = "ever.environment";
/// See [`LABEL_WORKSPACE`].
pub const LABEL_RESOURCE: &str = "ever.resource";
/// See [`LABEL_WORKSPACE`].
pub const LABEL_PROCESS: &str = "ever.process";
/// See [`LABEL_WORKSPACE`].
pub const LABEL_RELEASE: &str = "ever.release";
/// See [`LABEL_WORKSPACE`].
pub const LABEL_REPLICA: &str = "ever.replica";
/// The generation that created an object (the agent's own bookkeeping).
pub const LABEL_GENERATION: &str = "ever.generation";
/// The process definition's template hash (without the replica count).
pub const LABEL_TEMPLATE: &str = "ever.template";
/// On an app's own network ([`app_network_name`]): its name (spec 089 / H68 decision 12). The
/// containers on it carry no such label: the agent connects and disconnects a running container,
/// whose labels cannot change.
pub const LABEL_APP_NETWORK: &str = "ever.app-network";
/// Set on a container that runs as root because neither its process nor its image names a
/// user (decision 11: a warning, not a refusal).
pub const LABEL_ROOT: &str = "ever.root";
/// The definition's hash as the caller computed it: a replica of an earlier definition still
/// says which one it is during a replace.
pub const LABEL_SPEC: &str = "ever.spec";
/// Where the agent reads the container's own metrics (spec 037 / H16 decision 16):
/// `<network>:<port><path>`, see [`MetricsEndpoint::label`].
pub const LABEL_METRICS: &str = "ever.metrics";

/// Where the agent reads a process's own metrics (spec 037 / H16 decision 16): Prometheus text
/// format at `http://<replica's address on its network>:<port><path>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsEndpoint {
    /// The port.
    pub port: u16,
    /// The path, starting with `/`.
    pub path: String,
}

impl MetricsEndpoint {
    /// The [`LABEL_METRICS`] value of a replica on `network`.
    #[must_use]
    pub fn label(&self, network: &str) -> String {
        format!("{network}:{}{}", self.port, self.path)
    }

    /// The network and endpoint a [`LABEL_METRICS`] value names; `None` for anything else.
    #[must_use]
    pub fn parse_label(value: &str) -> Option<(String, Self)> {
        let (network, rest) = value.split_once(':')?;
        let slash = rest.find('/')?;
        let port: u16 = rest[..slash].parse().ok().filter(|p| *p > 0)?;
        (!network.is_empty()).then(|| {
            (
                network.to_owned(),
                Self {
                    port,
                    path: rest[slash..].to_owned(),
                },
            )
        })
    }
}

/// How a process's replicas are replaced by a new definition (decisions 13-16: H10's rollout
/// policy, executed on the node).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// New replicas first; an old one stops only once a new one is ready.
    #[default]
    Rolling,
    /// Every old replica stops before the new ones start (a process that cannot run twice).
    Recreate,
}

/// Why a replica cannot start (decision 16a), as an apply failure's and a failed rollout's
/// `cause`: seen by the agent before any probe, reported within seconds instead of at the
/// rollout's timeout.
pub mod cannot_start {
    /// The image cannot be pulled (missing, or the registry refused).
    pub const IMAGE_PULL: &str = "ImagePull";
    /// A fixed host port is taken.
    pub const PORT_IN_USE: &str = "PortInUse";
    /// Not enough memory, CPU, disk or GPUs on the node (the failure names which).
    pub const INSUFFICIENT: &str = "Insufficient";
    /// A mount is invalid (a missing source, a bad specification).
    pub const MOUNT: &str = "Mount";
    /// The engine refused a runtime option.
    pub const POLICY: &str = "Policy";
}

/// `registry.pull`: what a node asks One (an `ask`, spec 025) for an image it must pull and does
/// not hold (decision 19): a credential for the image's registry, minted for this pull.
pub const REGISTRY_PULL: &str = "registry.pull";

/// A `registry.pull` question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullAsk {
    /// The workload's workspace.
    pub workspace: String,
    /// Its resource (`res_…`, or `res_…@ref` for a per-ref instance).
    pub resource: String,
    /// The image, by digest.
    pub image: String,
}

/// The answer to a `registry.pull`: a short-lived credential for the image's registry, or `null`
/// (no registry of the workspace's there: the image is pulled as public). The node holds it for
/// the pull and forgets it; its `Debug` leaves the secret out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullCredential {
    /// The registry host it is for.
    pub registry: String,
    /// The user name.
    pub username: String,
    /// The password or token.
    pub secret: String,
    /// When it stops working (ms since the epoch).
    pub expires_at_ms: u64,
}

impl std::fmt::Debug for PullCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PullCredential")
            .field("registry", &self.registry)
            .field("username", &self.username)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish_non_exhaustive()
    }
}

/// `images.prepull`'s payload (decision 19): the images of a release about to roll out on this
/// node, pulled now so its rollout does not wait on them. The node pulls the ones it does not hold
/// in the background, each as an apply would (with a `registry.pull` credential), and keeps them
/// through a prune for [`PULLED_AHEAD_FOR_MS`] even when no apply names them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prepull {
    /// The workload's workspace.
    pub workspace: String,
    /// Its resource (`res_…`, or `res_…@ref` for a per-ref instance).
    pub resource: String,
    /// The images, by digest; at most [`PREPULL_MAX`].
    pub images: Vec<String>,
}

/// What `images.prepull` answers at once (the pulls go on after it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepullAnswer {
    /// Being pulled now.
    #[serde(default)]
    pub pulling: Vec<String>,
    /// Already on the node.
    #[serde(default)]
    pub held: Vec<String>,
    /// Not pulled: not a reference by digest (decision 19 pulls by digest only).
    #[serde(default)]
    pub refused: Vec<String>,
}

/// `secret.value`: what a node asks One (an `ask`, spec 025) for a secret one of its processes
/// needs (spec 025 decision 12): the value of a variable, or the content of a file, that a release
/// of a resource running on the node names. The node names the release, the process and the
/// variable (or the file's path), never where the value lives; One reads the release, checks the
/// resource runs on that server, and fetches the value from the secrets backend. The node holds it
/// in memory and never writes it outside a tmpfs.
pub const SECRET_VALUE: &str = "secret.value";

/// A secret as the node keeps it in its desired state: a reference, never the value. The
/// desired state's store refuses an object with a `secret` key that also carries `value`,
/// `data` or `plaintext` (spec 025).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SecretOnNode {
    /// The variable's name, or the file's path, as the release names it.
    pub secret: String,
    /// The release (`rel_…`).
    #[serde(rename = "ref")]
    pub release: String,
}

/// An environment variable whose value is a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretEnv {
    /// The variable's name.
    pub name: String,
    /// Where One finds its value.
    pub value_from: SecretOnNode,
}

/// A file a process receives (spec H09 decision 17): written under a tmpfs on the node and
/// mounted read-only at `path`. Its content is plain (`content`), a secret fetched just in time
/// (`secret`), or a part of a certificate One sends in the edge state and sends again on renewal
/// (`certificate`, spec H06 decision 10c), exactly one of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSpec {
    /// Where it appears in the container: an absolute path.
    pub path: String,
    /// Its mode.
    pub mode: u32,
    /// Its owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Its group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// Plain content (never secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Secret content, by reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<SecretOnNode>,
    /// A certificate's chain or key (spec H06 decision 10c): empty until an edge
    /// state carries the certificate for this file, then written in place on each one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<FileCertificate>,
}

/// The certificate a file holds (spec H06 decision 10c).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCertificate {
    /// The host it names.
    pub host: String,
    /// `true`: the private key; `false`: the chain.
    pub key: bool,
    /// The signal the process gets once its files for this host are rewritten (a renewal; never
    /// before it starts): `SIGHUP`, `SIGUSR1` or `SIGUSR2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

/// What a node's edge asks One of a request at a gated route (spec H06 decision 4a).
pub const EDGE_GATE: &str = "edge.gate";

/// What a node's edge asks One for a host's session, with the one-time code the browser brought
/// back from signing in.
pub const EDGE_GATE_SESSION: &str = "edge.gate_session";

/// A request at a gated route: `route` is the node route's id, the host and the path asked
/// for, and the host token from its cookie, if any.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateAsk {
    /// The node route's id.
    pub route: String,
    /// The host asked for.
    pub host: String,
    /// The path and query asked for.
    pub uri: String,
    /// The host token, if the request carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl std::fmt::Debug for GateAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateAsk")
            .field("route", &self.route)
            .field("host", &self.host)
            .field("uri", &self.uri)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// One's answer: in (as `account`), or not, with where to sign in or why not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateAnswer {
    /// The request passes.
    pub allow: bool,
    /// The account let in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Where to sign in first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Why a signed-in person is not let in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A host's session for the one-time `code`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateSessionAsk {
    /// The host the browser came back to.
    pub host: String,
    /// The one-time code it brought.
    pub code: String,
}

impl std::fmt::Debug for GateSessionAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateSessionAsk")
            .field("host", &self.host)
            .field("code", &"<redacted>")
            .finish()
    }
}

/// The host token for the cookie, and how long it lasts.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateSessionAnswer {
    /// The cookie's value.
    pub token: String,
    /// Its lifetime, in seconds.
    pub max_age_s: u32,
}

impl std::fmt::Debug for GateSessionAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateSessionAnswer")
            .field("token", &"<redacted>")
            .field("max_age_s", &self.max_age_s)
            .finish()
    }
}

/// What a node asks One for the certificate a process file holds, before the process starts
/// (spec H06 decision 10c): One answers only for a resource running on that server
/// that One recorded as taking that host's certificate (from the workload it applied), with the
/// certificate One holds for it.
pub const CERTIFICATE_VALUE: &str = "certificate.value";

/// A `certificate.value` ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertificateAsk {
    /// The workload's workspace.
    pub workspace: String,
    /// The resource (`res_x`, or `res_x@ref`).
    pub resource: String,
    /// The process.
    pub process: String,
    /// The host.
    pub host: String,
}

/// The answer to a `certificate.value`: held in memory; its `Debug` leaves the key out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertificateAnswer {
    /// The chain (PEM).
    pub chain_pem: String,
    /// The key (PEM).
    pub key_pem: String,
}

impl std::fmt::Debug for CertificateAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertificateAnswer")
            .field("key_pem", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// What a `secret.value` asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretAsk {
    /// The workload's workspace.
    pub workspace: String,
    /// Its resource (`res_…`, or `res_…@ref` for a per-ref instance).
    pub resource: String,
    /// The process that needs it.
    pub process: String,
    /// The secret: the variable's name or the file's path, in its release.
    #[serde(flatten)]
    pub secret: SecretOnNode,
    /// `env` for a variable, `file` for a file's content.
    pub kind: SecretKind,
}

/// What a secret is to the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    /// An environment variable.
    Env,
    /// A file's content.
    File,
    /// An encrypted volume's key (spec 034 / H13 decision 19): `secret` names the `volume`
    /// resource (`res_…`); no process and no release. `ref` is empty for the current key, a
    /// version for that version's key, or [`NEXT_KEY`]. The node holds it in memory only and
    /// hands it to the volume helper over a pipe.
    VolumeKey,
}

/// The `ref` of a [`SecretKind::VolumeKey`] ask for the next key of a rotation under way
/// (decision 21): a node that opens a volume while one is under way may find the
/// current key's slot gone already. `not_found` when no rotation is under way.
pub const NEXT_KEY: &str = "next";

/// The answer to a `secret.value`: the value, held in memory; its `Debug` leaves it out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretAnswer {
    /// The value.
    pub value: String,
}

impl std::fmt::Debug for SecretAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretAnswer").finish_non_exhaustive()
    }
}

/// The most images one `images.prepull` names.
pub const PREPULL_MAX: usize = 32;

/// How long an image pulled ahead stays through a prune when no apply names it: a day, longer
/// than a deployment waits for its approvals to start (spec 031's approvals wait up to 72 h; one
/// that waits longer pulls at its rollout, as before).
pub const PULLED_AHEAD_FOR_MS: u64 = 24 * 60 * 60 * 1000;

/// Whether `image` is a reference by digest (`name@sha256:<64 hex digits>`).
#[must_use]
pub fn by_digest(image: &str) -> bool {
    image.split_once("@sha256:").is_some_and(|(name, hex)| {
        !name.is_empty() && hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// The name local-mode images live under (spec 032 / H11 decision 29): an image there is the
/// engine's own, made by a build on this node, and never pulled.
pub const LOCAL_IMAGES: &str = "ever.local";

/// The engine's id of a local-mode image (`ever.local/<name>@sha256:<id>` is `sha256:<id>`);
/// `None` for any other reference.
#[must_use]
pub fn local_image_id(image: &str) -> Option<String> {
    let rest = image.strip_prefix(LOCAL_IMAGES)?.strip_prefix('/')?;
    let (_, hex) = rest.split_once("@sha256:")?;
    by_digest(image).then(|| format!("sha256:{hex}"))
}

/// A process's rollout policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutSpec {
    /// The strategy.
    #[serde(default)]
    pub strategy: Strategy,
    /// Replicas above the desired count while rolling.
    #[serde(default = "one")]
    pub max_surge: u32,
    /// Replicas below the desired count while rolling.
    #[serde(default)]
    pub max_unavailable: u32,
    /// How long a new replica is ready before it counts.
    #[serde(default)]
    pub min_ready_s: u32,
    /// How long the rollout may take before it is abandoned (decision 16).
    #[serde(default = "ten_minutes")]
    pub timeout_s: u32,
}

const fn one() -> u32 {
    1
}

const fn ten_minutes() -> u32 {
    600
}

impl RolloutSpec {
    /// The surge the rollout uses: `max_surge`, or one when it allows neither a surge nor an
    /// unavailable replica (a rollout that could not move otherwise). With a surge of 0 and
    /// replicas allowed unavailable, an old replica stops before each new one starts.
    #[must_use]
    pub const fn surge(&self) -> u32 {
        if self.max_surge == 0 && self.max_unavailable == 0 {
            1
        } else {
            self.max_surge
        }
    }
}

impl Default for RolloutSpec {
    fn default() -> Self {
        Self {
            strategy: Strategy::Rolling,
            max_surge: 1,
            max_unavailable: 0,
            min_ready_s: 0,
            timeout_s: 600,
        }
    }
}

/// Where a process's replacement stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutStatus {
    /// `resource/process`.
    pub key: String,
    /// The definition being rolled out (template hash).
    pub template: String,
    /// `progressing`, `done` or `failed`.
    pub state: String,
    /// Why it failed, for a person: what the probes and the engine said last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Why it failed, for a program: `timeout`, `crash-loop` or a [`cannot_start`] cause (absent
    /// from an agent that predates it: read as `timeout`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// When it started (ms since the epoch).
    pub started_ms: u64,
}

impl RolloutStatus {
    /// Being carried out.
    pub const PROGRESSING: &'static str = "progressing";
    /// Every replica is of the new definition and ready.
    pub const DONE: &'static str = "done";
    /// Abandoned: the old replicas keep serving.
    pub const FAILED: &'static str = "failed";
    /// Failed: not ready by its timeout.
    pub const TIMEOUT: &'static str = "timeout";
    /// Failed: a new replica restarted over and over.
    pub const CRASH_LOOP: &'static str = "crash-loop";
}

/// The scope of one workload: its environment and resource (`<environment>/<resource>`).
#[must_use]
pub fn scope_key(environment: &str, resource: &str) -> String {
    format!("{environment}/{resource}")
}

/// Everything the node must run (the payload of `apply`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NodeState {
    /// Strictly increasing per node: an older one is refused.
    pub generation: u64,
    /// The project-environment networks.
    #[serde(default)]
    pub networks: Vec<NetworkSpec>,
    /// Every process placed on the node.
    #[serde(default)]
    pub processes: Vec<ProcessSpec>,
    /// Images the node keeps through a prune (decision 20).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_images: Vec<String>,
    /// The workloads this state covers ([`scope_key`]s); absent: all of the node. Every process
    /// must be in the scope, and managed objects outside it are left as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Vec<String>>,
    /// The volumes the node holds for these workloads (spec 034 / H13): created before their
    /// processes start. A volume missing from a later state is left as it is, never deleted
    /// (decision 9); only `volume.delete` removes one. Absent when there are none, so a state
    /// without volumes reads as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<crate::volume::VolumeCreate>,
    /// The workloads' volumes that live inside their containers (a tmpfs, spec 034 / H13): the
    /// node creates nothing for them and `observe` echoes them back as held.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inline_volumes: Vec<crate::volume::VolumePart>,
    /// The workloads' scheduled jobs (spec 040 / H19 decision 8): each fires on the node, as a run
    /// of one of [`NodeState::processes`]. Absent when there are none, so a state without jobs
    /// reads as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<crate::job::JobSpec>,
}

/// A project-environment network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSpec {
    /// `ever-<project>-<environment>` ([`network_name`]).
    pub name: String,
    /// Its `ever.*` labels (project, environment, workspace).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// How a process restarts (decision 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Restart {
    /// Always (long-running processes).
    #[default]
    Always,
    /// When it exits with an error.
    OnFailure,
    /// Never (jobs).
    Never,
}

/// A port a process listens on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortSpec {
    /// Its name (routes name it).
    pub name: String,
    /// The container port.
    pub port: u16,
    /// `tcp` or `udp`.
    #[serde(default = "tcp")]
    pub protocol: String,
}

fn tcp() -> String {
    "tcp".into()
}

/// Resource limits (decision 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Limits {
    /// CPU in millicores (0: none).
    #[serde(default)]
    pub cpu_millis: u32,
    /// Memory in MiB (0: none).
    #[serde(default)]
    pub memory_mib: u32,
    /// Processes at most (default 4096).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<u32>,
    /// GPUs passed through (decision 10a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<Gpu>,
}

/// The GPUs a process gets (decision 10a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gpu {
    /// Every GPU of the node.
    All,
    /// This many.
    Count(u32),
}

/// A tmpfs in the container.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tmpfs {
    /// Where.
    pub path: String,
    /// Its size in MiB.
    pub size_mib: u32,
    /// Its owner (spec 034 / H13); root when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Its group; root's when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// Its mode, at most `0o7777`; the engine's default (`1777`) when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

/// Scratch disk in the container (spec 034 / H13 decision 13, a tmpfs on `disk`): an engine
/// anonymous volume removed with the container. The size is advisory: the engine's local
/// volumes have no quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scratch {
    /// Where.
    pub path: String,
    /// Its advisory size in MiB.
    pub size_mib: u32,
}

/// A `ulimit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UlimitSpec {
    /// The soft limit.
    pub soft: i64,
    /// The hard limit.
    pub hard: i64,
}

/// What a process asks of its container beyond its image, command and size (decision 11a),
/// already checked by One: the node passes it to the engine as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSpec {
    /// Capabilities added back after all are dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,
    /// Namespaced kernel parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sysctls: BTreeMap<String, String>,
    /// Host devices (`/dev/x[:/dev/y[:rwm]]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
    /// The size of `/dev/shm` in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_mib: Option<u32>,
    /// tmpfs mounts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tmpfs: Vec<Tmpfs>,
    /// Scratch disk removed with the container (spec 034 / H13). An agent without it lets the
    /// container write to its own layer, which goes with it too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<Scratch>,
    /// A tiny init as PID 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<bool>,
    /// The stop signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    /// The host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// Extra `/etc/hosts` entries (`name:address`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_hosts: Vec<String>,
    /// `ulimit`s by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ulimits: BTreeMap<String, UlimitSpec>,
    /// A read-only root filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_root: Option<bool>,
    /// A privileged container (One placed it only where that is allowed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,
}

/// One process of a resource, as the node runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpec {
    /// The workspace, project and environment it belongs to.
    pub workspace: String,
    /// See [`ProcessSpec::workspace`].
    pub project: String,
    /// See [`ProcessSpec::workspace`].
    pub environment: String,
    /// The resource and its process.
    pub resource: String,
    /// See [`ProcessSpec::resource`].
    pub process: String,
    /// The release it runs (empty when the caller names none).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release: String,
    /// The definition's template hash (without the replica count): names carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// The definition's hash as the caller computes it, answered back by `observe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_hash: Option<String>,
    /// The image, by digest (`registry/repository@sha256:…`).
    pub image: String,
    /// The entrypoint and its arguments (empty: the image's).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// See [`ProcessSpec::command`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment values (secret values never travel here: they are fetched on the node).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Its ports.
    #[serde(default)]
    pub ports: Vec<PortSpec>,
    /// Its limits.
    #[serde(default)]
    pub limits: Limits,
    /// How it restarts.
    #[serde(default)]
    pub restart: Restart,
    /// The user it runs as (the image's when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// How many replicas.
    pub replicas: u32,
    /// The network of its project-environment ([`network_name`]), which it joins unless
    /// [`ProcessSpec::app_only`].
    pub network: String,
    /// The networks it joins besides [`ProcessSpec::network`] (spec 089 / H68 decision 12): its
    /// app's own network, for every other process of an app with a helper that answers on a port
    /// and for the resources made for that app. A change connects or disconnects its running
    /// containers, with no restart. Empty for every other process, so its state serialises
    /// exactly as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_networks: Vec<String>,
    /// The names it answers on besides its process's name, on its app's own network when it
    /// joins that beside its environment's (spec 089 / H68 decision 12): for the process that
    /// answers for its resource ([`ProcessSpec::aliases`]), the same host
    /// (`<resource>.<environment>.internal`: the URL's host of a database made for the app, or the
    /// app's own), so the app's helpers, on that network alone, reach it by the address the app is
    /// given. Empty for every other process, and then not serialised.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_aliases: Vec<String>,
    /// On its app's own network alone (spec 089 / H68 decision 12: a helper only its app reaches
    /// that answers on a port): the agent joins it to [`ProcessSpec::extra_networks`] and not to
    /// [`ProcessSpec::network`]. An agent that predates it joins it to its environment's network
    /// alone, where it is reached as before. False for every other process, and then not
    /// serialised.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app_only: bool,
    /// More names it is reached by on its home network ([`ProcessSpec::home_network`]) besides
    /// its process's name (spec 026 / H05 decision 5): the host its resource's outputs name for
    /// it, `<resource>.<environment>.internal` (a database's URL host, an app's `internal_host`);
    /// for a helper on its app's network alone, `<process>.<the app's internal_host>` (spec 089 /
    /// H68 decision 12). Empty for most processes, and then not serialized.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Its readiness check, run by the node (decision 8): a replica serves once it passes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<ProbeSpec>,
    /// Its liveness check: failing it restarts the replica.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness: Option<ProbeSpec>,
    /// What it asks of its container beyond the defaults (decision 11a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeSpec>,
    /// How a new definition replaces the replicas (the default: rolling, one at a time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<RolloutSpec>,
    /// Seconds between the stop signal and the kill (30 unless set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace_s: Option<u32>,
    /// Processes of the same workload that must be up before this one starts (decision 17).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<StartAfter>,
    /// Environment variables whose values are secrets (spec 025 decision 12): by reference, fetched
    /// just in time from One, never in the desired state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_env: Vec<SecretEnv>,
    /// Files it receives (spec H09 decision 17), mounted read-only from a tmpfs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileSpec>,
    /// The node's volumes it mounts (spec 034 / H13): each one of the state's
    /// [`NodeState::volumes`] (or one the node already holds), by its name `ever-<id>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeMountSpec>,
    /// Where the agent reads the process's own metrics (spec 037 / H16 decision 16); its
    /// replicas carry it as [`LABEL_METRICS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<MetricsEndpoint>,
}

/// A node volume's IO limits (spec 034 / H13 decision 11): the engine throttles the volume's
/// device for the container that mounts it; each absent one is unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeIo {
    /// Reads, MB per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_mbps: Option<u32>,
    /// Writes, MB per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_mbps: Option<u32>,
    /// Reads per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_iops: Option<u32>,
    /// Writes per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_iops: Option<u32>,
}

/// A node volume, or a host path, mounted into a process (spec 034 / H13).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeMountSpec {
    /// The volume's name on the node (`ever-<id>`); for a bind volume, the workload's name for
    /// it.
    pub name: String,
    /// Where it appears in the container: an absolute path.
    pub path: String,
    /// Mounted read-only.
    #[serde(default)]
    pub read_only: bool,
    /// A bind volume: the host path mounted (decision 12). The node checks it again with its
    /// links resolved ([`crate::volume::bind_denied`]) and mounts the resolved path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    /// The volume's IO limits (decision 11), on the mount so every replica of the process,
    /// a rollout's own included, takes them; only an `image` volume has a device to throttle.
    /// An agent from before them refuses a mount that has them, rather than run unthrottled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io: Option<VolumeIo>,
    /// A directory below the bind volume's host path to mount instead: relative, without `..`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_path: Option<String>,
}

/// A process another one of the same workload waits for (decision 17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAfter {
    /// The process's name.
    pub process: String,
    /// Up means ready (by its readiness probe, else running), not only running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub healthy: bool,
}

/// How a probe checks (decision 8: from the node, never from inside the image).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeKind {
    /// An HTTP GET on the replica's port, answered 2xx or 3xx.
    Http,
    /// A TCP connection to the replica's port.
    Tcp,
    /// A command in the replica, exiting 0.
    Exec,
}

/// One health check of a process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSpec {
    /// What is checked.
    pub kind: ProbeKind,
    /// `http` and `tcp`: the container port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// `http`: the path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `exec`: the command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Seconds between checks.
    pub period_s: u32,
    /// Seconds before one check fails.
    pub timeout_s: u32,
    /// Consecutive failures before the probe fails.
    pub failure_threshold: u32,
}

/// The first 12 characters of a release id after its prefix, for names.
#[must_use]
pub fn release_short(release: &str) -> String {
    let id = release.split_once('_').map_or(release, |(_, rest)| rest);
    id.chars().take(12).collect::<String>().to_ascii_lowercase()
}

/// A name part the engine takes: `[a-z0-9_.-]`, other characters as `-`.
fn part(text: &str) -> String {
    text.chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The network of a project-environment. It never holds a dot (a dot in an id or a name reads
/// as `-`, and ids hold none), so an app's own network ([`app_network_name`]) is never one.
#[must_use]
pub fn network_name(project: &str, environment: &str) -> String {
    format!(
        "ever-{}-{}",
        network_part(project),
        network_part(environment)
    )
}

/// [`part`] for a network's name: without a dot, which only [`app_network_name`] puts there.
fn network_part(text: &str) -> String {
    part(text).replace('.', "-")
}

/// The own network of one app of a project-environment, `<environment's network>.<app>` (spec
/// 089 / H68 decision 12): a helper of the app that answers on a port joins it alone, and the
/// app's other processes and the resources made for the app join it beside [`network_name`], so
/// the helper reaches its app and its app's needs and nothing else of the environment reaches the
/// helper. Not internal: what may leave the node is as for the environment's. The dot, which no
/// environment's network holds, tells it from every environment's network ([`app_of_network`]).
#[must_use]
pub fn app_network_name(project: &str, environment: &str, app: &str) -> String {
    format!(
        "{}.{}",
        network_name(project, environment),
        network_part(app)
    )
}

/// The app whose own network ([`app_network_name`]) `network` is, for a process of `project`'s
/// `environment`: none for an environment's network, and none for another environment's app,
/// whatever the environments are named.
#[must_use]
pub fn app_of_network<'a>(network: &'a str, project: &str, environment: &str) -> Option<&'a str> {
    let app = network
        .strip_prefix(network_name(project, environment).as_str())?
        .strip_prefix('.')?;
    (!app.is_empty() && !app.contains('.')).then_some(app)
}

impl ProcessSpec {
    /// The network its containers are created on and found on by their address:
    /// [`ProcessSpec::network`], or its app's own network when it joins that alone
    /// ([`ProcessSpec::app_only`]).
    #[must_use]
    pub fn home_network(&self) -> &str {
        match self.extra_networks.first() {
            Some(app) if self.app_only => app,
            _ => &self.network,
        }
    }

    /// Every network it joins, [`ProcessSpec::home_network`] first.
    #[must_use]
    pub fn networks(&self) -> Vec<String> {
        let home = self.home_network();
        std::iter::once(home)
            .chain(
                self.extra_networks
                    .iter()
                    .map(String::as_str)
                    .filter(|n| *n != home),
            )
            .map(str::to_owned)
            .collect()
    }

    /// The app's own network it joins ([`app_network_name`]), if it joins one.
    #[must_use]
    pub fn app_network(&self) -> Option<String> {
        self.networks()
            .into_iter()
            .find(|n| app_of_network(n, &self.project, &self.environment).is_some())
    }

    /// `resource/process`: how the node and One name it.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}/{}", self.resource, self.process)
    }

    /// Its workload's [`scope_key`].
    #[must_use]
    pub fn scope(&self) -> String {
        scope_key(&self.environment, &self.resource)
    }

    /// The 12 characters that name its definition: the template hash's (without its
    /// `sha256:`), else the release's. A container name takes `[a-z0-9_.-]` only, and its files
    /// directory is named after it.
    #[must_use]
    pub fn definition(&self) -> String {
        self.template.as_deref().map_or_else(
            || release_short(&self.release),
            |t| {
                let hex = t.split_once(':').map_or(t, |(_, hex)| hex);
                part(&hex.chars().take(12).collect::<String>())
            },
        )
    }

    /// The name of replica `replica` (0-based). It holds no environment: a resource id belongs to
    /// one environment, so two processes never take one name, and the agent refuses a state in
    /// which they would (spec 026 / H05 decision 5).
    #[must_use]
    pub fn container_name(&self, replica: u32) -> String {
        format!(
            "ever-{}-{}-{replica}-{}",
            part(&self.resource),
            part(&self.process),
            self.definition()
        )
    }

    /// The labels of replica `replica`.
    #[must_use]
    pub fn labels(&self, replica: u32, generation: u64) -> BTreeMap<String, String> {
        [
            (MANAGED, "true".to_owned()),
            (LABEL_WORKSPACE, self.workspace.clone()),
            (LABEL_PROJECT, self.project.clone()),
            (LABEL_ENVIRONMENT, self.environment.clone()),
            (LABEL_RESOURCE, self.resource.clone()),
            (LABEL_PROCESS, self.process.clone()),
            (LABEL_RELEASE, self.release.clone()),
            (LABEL_REPLICA, replica.to_string()),
            (LABEL_GENERATION, generation.to_string()),
            (LABEL_TEMPLATE, self.template.clone().unwrap_or_default()),
            (LABEL_SPEC, self.spec_hash.clone().unwrap_or_default()),
            (
                LABEL_METRICS,
                self.metrics
                    .as_ref()
                    .map(|m| m.label(self.home_network()))
                    .unwrap_or_default(),
            ),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }
}

/// What an `apply` changes (or would change, with `plan_only`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NodePlan {
    /// Containers to create (names).
    #[serde(default)]
    pub create: Vec<String>,
    /// Managed containers to remove (names).
    #[serde(default)]
    pub remove: Vec<String>,
    /// Containers that stay as they are.
    #[serde(default)]
    pub keep: Vec<String>,
    /// Networks to create.
    #[serde(default)]
    pub networks_create: Vec<String>,
    /// Managed networks to remove (no process uses them any more).
    #[serde(default)]
    pub networks_remove: Vec<String>,
    /// Running containers an apply made answer by their process's more names
    /// ([`ProcessSpec::aliases`]), with no restart (spec 026 / H05 decision 5). Empty in a plan
    /// made without applying, and then not serialized.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejoined: Vec<Rejoined>,
}

/// A running container that left its network and joined it again by more names
/// ([`NodePlan::rejoined`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejoined {
    /// The container.
    pub container: String,
    /// The network.
    pub network: String,
    /// Its new address there, when the engine refused its old one and it joined at another (its
    /// open connections ended); `None` when it kept its address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_address: Option<String>,
}

impl NodePlan {
    /// Whether it changes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.create.is_empty()
            && self.remove.is_empty()
            && self.networks_create.is_empty()
            && self.networks_remove.is_empty()
            && self.rejoined.is_empty()
    }
}

/// One container as the node sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedContainer {
    /// Its name.
    pub name: String,
    /// `resource/process`.
    pub key: String,
    /// Its replica.
    pub replica: u32,
    /// Its release.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release: String,
    /// Its definition's template hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Its environment (with the resource in `key`, its workload's scope).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment: String,
    /// `running`, `exited`, `created`, `restarting`, …
    pub state: String,
    /// The exit code of an exited container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// Its image.
    pub image: String,
    /// Whether it passes its readiness probe; absent for a process without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<bool>,
    /// How many times it was restarted (by the engine's restart policy or a failed liveness
    /// probe).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub restarts: u32,
    /// It last ended because it ran out of memory.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub oom_killed: bool,
    /// It runs as root (neither its process nor its image names a user).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub root: bool,
    /// The hash of the definition it was created for ([`LABEL_SPEC`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_hash: Option<String>,
    /// Being drained before it stops (out of the edge's upstreams).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draining: bool,
    /// The networks it is on now (spec 089 / H68 decision 12: the agent connects a running
    /// container to its app's network, or disconnects it). Empty when the agent does not say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,
    /// The names it is reached by on its process's home network ([`ProcessSpec::home_network`]),
    /// as the engine lists them (spec 026 / H05 decision 5). Empty from an agent that predates
    /// them, and then not serialized.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
const fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// What the node corrected on its own against the processes last applied (H04 decision 12): while
/// One is away, and whenever its reconcile runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drift {
    /// When (milliseconds since the epoch, the node's clock).
    pub at_ms: u64,
    /// `recreated` (a container was missing), `restarted` (one had stopped), `removed` (one was
    /// not asked for).
    pub action: String,
    /// The container.
    pub container: String,
    /// Its workload's [`scope_key`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scope: String,
}

/// What `observe` answers (for the scopes asked, or all of the node): the managed containers,
/// the processes last applied and the last generation applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NodeObserved {
    /// The last generation applied.
    pub generation: u64,
    /// The managed containers.
    pub containers: Vec<ObservedContainer>,
    /// The processes last applied.
    #[serde(default)]
    pub desired: Vec<ProcessSpec>,
    /// What the node corrected on its own, newest last (at most 50 kept).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<Drift>,
    /// The replacements in progress, or ended last, per process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollouts: Vec<RolloutStatus>,
    /// The volumes of the observed workloads the node holds now (spec 034 / H13): each one the
    /// last applied state asked for that exists on the engine, with what One said of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<crate::volume::VolumeCreate>,
    /// The observed workloads' inline volumes (a tmpfs), as the last applied state named them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inline_volumes: Vec<crate::volume::VolumePart>,
}

/// The event a node sends when what runs for a workload changes, and every five minutes for
/// each workload as a snapshot (decision 12a): `{ "scope", "hash", "observed" }`.
pub const WORKLOADS_OBSERVED: &str = "workloads.observed";

/// The payload of [`WORKLOADS_OBSERVED`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadsObserved {
    /// The workload ([`scope_key`]).
    pub scope: String,
    /// A hash of `observed`: One acts only when it changes.
    pub hash: String,
    /// What runs for it.
    pub observed: NodeObserved,
}

/// `logs.range`: lines of one workload's processes, read on the node from the engine (decision
/// 12: the engine keeps them, rotated; reading them works offline too).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRange {
    /// The workload ([`scope_key`]).
    pub scope: String,
    /// One process; all of them when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// One replica; all of them when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<u32>,
    /// Resume after this line's cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// The last this many lines (ignored with `after`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<u32>,
    /// At most this many lines.
    pub limit: u32,
}

impl LogRange {
    /// The most lines one read answers, whatever it asks.
    pub const MAX: u32 = 10_000;
}

/// One line as the node read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeLogLine {
    /// Its position ([`LogCursor`]), stable across reads.
    pub cursor: String,
    /// The process that wrote it.
    pub process: String,
    /// Its replica.
    pub replica: u32,
    /// Written to standard error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stderr: bool,
    /// When (nanoseconds since the epoch, the engine's timestamp).
    pub at_ns: u64,
    /// The text, without its line ending.
    pub text: String,
}

/// A line's position: its time, then its replica, its order among lines of the same container
/// at the same instant, and its container. Lines sort by it, and the same line always has the
/// same cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogCursor {
    /// Nanoseconds since the epoch.
    pub at_ns: u64,
    /// The replica.
    pub replica: u32,
    /// The order among the container's lines with the same timestamp.
    pub seq: u32,
    /// A hash of the container's name (two containers of one replica during a replace).
    pub container: u64,
}

impl LogCursor {
    /// `at_ns.replica.seq.container`, fixed width so that cursors sort as text too.
    #[must_use]
    pub fn text(&self) -> String {
        format!(
            "{:020}.{:05}.{:06}.{:016x}",
            self.at_ns, self.replica, self.seq, self.container
        )
    }

    /// A cursor from its text; `None` when it is not one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.');
        let cursor = Self {
            at_ns: parts.next()?.parse().ok()?,
            replica: parts.next()?.parse().ok()?,
            seq: parts.next()?.parse().ok()?,
            container: u64::from_str_radix(parts.next()?, 16).ok()?,
        };
        parts.next().is_none().then_some(cursor)
    }
}

/// FNV-1a of a container's name, for [`LogCursor::container`].
#[must_use]
pub fn name_hash(name: &str) -> u64 {
    name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        LABEL_METRICS, LogCursor, MANAGED, MetricsEndpoint, ProcessSpec, by_digest, network_name,
        release_short,
    };

    #[test]
    fn a_pre_pull_takes_references_by_digest_only() {
        let hex = "0f".repeat(32);
        assert!(by_digest(&format!("ghcr.io/acme/web@sha256:{hex}")));
        assert!(by_digest(&format!("acme/web:1.4@sha256:{hex}")));
        assert!(!by_digest("ghcr.io/acme/web:1.4"));
        assert!(!by_digest(&format!("@sha256:{hex}")));
        assert!(!by_digest("ghcr.io/acme/web@sha256:abc"));
        assert!(!by_digest(&format!("acme/web@sha256:{}", "z".repeat(64))));
        assert_eq!(
            super::local_image_id(&format!("ever.local/ws_1/web@sha256:{hex}")),
            Some(format!("sha256:{hex}"))
        );
        assert_eq!(
            super::local_image_id(&format!("ghcr.io/acme/web@sha256:{hex}")),
            None
        );
        assert_eq!(
            super::local_image_id(&format!("ever.localhost/web@sha256:{hex}")),
            None
        );
        assert_eq!(super::local_image_id("ever.local/web:1"), None);
    }

    /// Spec 037 / H16 decision 16: a process's metrics endpoint is a label of its replicas,
    /// absent when it declares none.
    #[test]
    fn a_metrics_endpoint_is_a_replica_label() {
        let mut p = web();
        assert!(!p.labels(0, 1).contains_key(LABEL_METRICS));
        p.metrics = Some(MetricsEndpoint {
            port: 9100,
            path: "/metrics".into(),
        });
        let label = p.labels(0, 1)[LABEL_METRICS].clone();
        assert_eq!(label, format!("{}:9100/metrics", p.network));
        assert_eq!(
            MetricsEndpoint::parse_label(&label).map(|(n, e)| (n, e.port)),
            Some((p.network.clone(), 9100))
        );
    }

    fn web() -> ProcessSpec {
        ProcessSpec {
            workspace: "ws_1".into(),
            project: "prj_1".into(),
            environment: "production".into(),
            resource: "res_01JABCDEFG".into(),
            process: "web".into(),
            release: "rel_01JXYZ0123456789".into(),
            image: "ghcr.io/acme/web@sha256:abc".into(),
            command: vec![],
            args: vec![],
            env: std::collections::BTreeMap::default(),
            ports: vec![],
            limits: super::Limits::default(),
            restart: super::Restart::default(),
            user: None,
            template: None,
            spec_hash: None,
            replicas: 2,
            network: network_name("prj_1", "production"),
            extra_networks: Vec::new(),
            app_aliases: Vec::new(),
            app_only: false,
            aliases: Vec::new(),
            readiness: None,
            liveness: None,
            runtime: None,
            rollout: None,
            stop_grace_s: None,
            depends_on: Vec::new(),
            secret_env: Vec::new(),
            metrics: None,
            files: Vec::new(),
            volumes: Vec::new(),
        }
    }

    #[test]
    fn names_and_labels_follow_decisions_4_and_5() {
        let p = web();
        assert_eq!(p.key(), "res_01JABCDEFG/web");
        assert_eq!(
            p.container_name(1),
            "ever-res_01jabcdefg-web-1-01jxyz012345"
        );
        assert_eq!(network_name("prj_1", "Prod Env"), "ever-prj_1-prod-env");
        assert_eq!(
            super::app_network_name("prj_1", "Prod Env", "shop"),
            "ever-prj_1-prod-env.shop"
        );
        // Spec 089 / H68 decision 12: a process with no network of its app's says nothing more.
        let text = serde_json::to_string(&p).unwrap();
        assert!(!text.contains("extra_networks"), "{text}");
        assert_eq!(release_short("rel_01JXYZ0123456789"), "01jxyz012345");
        // A template hash names the definition by its hex alone: the engine refuses a `:` in a
        // container name, and the files directory named after it is a stream path on Windows.
        let mut templated = web();
        templated.template = Some(format!("sha256:ABCDEF{}", "0".repeat(58)));
        assert_eq!(
            templated.container_name(0),
            "ever-res_01jabcdefg-web-0-abcdef000000"
        );
        let labels = p.labels(1, 7);
        assert_eq!(labels[MANAGED], "true");
        assert_eq!(labels["ever.replica"], "1");
        assert_eq!(labels["ever.generation"], "7");
        assert_eq!(labels["ever.environment"], "production");
        // Spec 089 / H68 decision 12: the app's network a process joins, if any; its containers
        // never carry it as a label (the agent connects a running one, whose labels are fixed).
        assert_eq!(p.app_network(), None);
        assert!(!labels.contains_key(super::LABEL_APP_NETWORK));
        let app = super::app_network_name("prj_1", "production", "shop");
        let mut beside = web();
        beside.extra_networks = vec![app.clone()];
        let mut helper = web();
        helper.extra_networks = vec![app.clone()];
        helper.app_only = true;
        for p in [&beside, &helper] {
            assert_eq!(p.app_network().as_deref(), Some(app.as_str()));
            assert!(!p.labels(0, 1).contains_key(super::LABEL_APP_NETWORK));
        }
        // A helper joins its app's network alone, and is found there; the processes beside it
        // join both. Its environment's network stays named, for an agent that predates
        // `app_only`, which joins it there alone, as before.
        assert_eq!(helper.home_network(), app);
        assert_eq!(helper.networks(), std::slice::from_ref(&app));
        assert_eq!(helper.network, p.network);
        assert_eq!(beside.home_network(), p.network);
        assert_eq!(beside.networks(), [p.network.clone(), app.clone()]);
        assert_eq!(p.networks(), std::slice::from_ref(&p.network));
        let text = serde_json::to_string(&p).unwrap();
        assert!(
            !text.contains("app_only") && !text.contains("app_aliases"),
            "{text}"
        );
    }

    /// Spec 089 / H68 decision 12: an app's own network is never an environment's, nor another
    /// environment's app's, whatever the environments are named (`<env>-<app>`, `<env>.<app>`).
    #[test]
    fn an_app_network_is_told_from_every_other_network() {
        use super::{app_network_name, app_of_network};

        let own = app_network_name("prj_1", "prod", "shop");
        assert_eq!(own, "ever-prj_1-prod.shop");
        assert_eq!(app_of_network(&own, "prj_1", "prod"), Some("shop"));
        assert_eq!(app_of_network(&own, "prj_1", "prod-shop"), None);
        assert_eq!(app_of_network(&own, "prj_2", "prod"), None);
        assert_eq!(network_name("prj_1", "prod.shop"), "ever-prj_1-prod-shop");
        for other in [
            network_name("prj_1", "prod"),
            network_name("prj_1", "prod-shop"),
            network_name("prj_1", "prod.shop"),
            app_network_name("prj_1", "prod-shop", "x"),
            app_network_name("prj_1", "prod.shop", "x"),
        ] {
            assert_eq!(app_of_network(&other, "prj_1", "prod"), None, "{other}");
        }
        // A process of the environment `prod-shop` is on no app's network.
        let mut neighbour = web();
        neighbour.environment = "prod-shop".into();
        neighbour.network = network_name(&neighbour.project, "prod-shop");
        let mut beside = web();
        beside.environment = "prod".into();
        beside.network = network_name(&beside.project, "prod");
        assert_eq!(neighbour.app_network(), None);
        beside.extra_networks = vec![neighbour.network.clone()];
        assert_eq!(beside.app_network(), None);
        beside.extra_networks = vec![app_network_name(&beside.project, "prod", "shop")];
        assert_eq!(
            beside.app_network(),
            Some(app_network_name(&beside.project, "prod", "shop"))
        );
    }

    #[test]
    fn a_node_state_travels_as_json() {
        let state = super::NodeState {
            inline_volumes: Vec::new(),
            jobs: Vec::new(),
            generation: 3,
            networks: vec![],
            processes: vec![web()],
            keep_images: vec![],
            scope: None,
            volumes: vec![],
        };
        let value = serde_json::to_value(&state).unwrap();
        // A state without volumes reads as before H13.
        assert!(value.get("volumes").is_none());
        assert_eq!(value["processes"][0]["restart"], "always");
        assert_eq!(
            serde_json::from_value::<super::NodeState>(value).unwrap(),
            state
        );
    }

    #[test]
    fn a_log_cursor_reads_back_and_sorts_as_text() {
        let a = LogCursor {
            at_ns: 1_700_000_000_000_000_001,
            replica: 1,
            seq: 0,
            container: 0xabc,
        };
        let b = LogCursor { seq: 1, ..a };
        assert_eq!(LogCursor::parse(&a.text()), Some(a));
        assert!(a < b && a.text() < b.text());
        assert_eq!(LogCursor::parse("not.a.cursor"), None);
        assert_eq!(LogCursor::parse(&format!("{}.x", a.text())), None);
    }
}
