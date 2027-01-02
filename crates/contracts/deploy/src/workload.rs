//! The workload spec (spec 022 / H01 decisions 12–14): the one target-neutral form every resource
//! kind compiles to, next to [`crate::DeployTarget`] (which it does not change).
//!
//! A [`Workload`] names processes (images by digest, commands, environment, ports, probes, sizes,
//! replicas, restart policy, mounts), routes, volumes, jobs and the resources it depends on.
//! Targets (spec 024 / H03) diff two workloads **by hash, per process**: [`Workload::hash`] is the
//! SHA-256 of [`canonical_json`] (keys sorted, no whitespace), so two workloads are equal exactly
//! when their hashes are.
//!
//! **Values are resolved before a workload exists** (decision 14): an image is always a digest (a
//! tag is resolved at release time), a `secret_ref` stays a reference until the node agent
//! fetches it just in time, and a `resource_ref` (a database's URL) becomes a secret reference,
//! never a value. A workload therefore never holds a secret value.
//!
//! **Growing it (decision 29).** Later specs add fields (autoscaling, metrics, runtimes, GPUs,
//! volume and job details, machines). Every field added after H01 is optional and **skipped when
//! absent** (`#[serde(default, skip_serializing_if = …)]`), so a workload that does not use it
//! serialises, and hashes, exactly as before. The golden hashes in `fixtures/workloads/` are the
//! proof (A-H01-14): they were recorded with this module's first version and a test checks them.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use utoipa::ToSchema;

pub use crate::runtime_options::{
    AllGpus, CAP_ALLOW_LIST, GpuRequest, RuntimeOptions, TmpfsMount, Ulimit,
};

/// The workload of one resource in one environment.
///
/// `Default` is the empty workload: a test or a fixture that names only the fields it cares
/// about ends with `..Workload::default()`, so a field added later touches no such literal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Workload {
    /// The long-running processes (a worker is a process without a route).
    #[serde(default)]
    pub processes: Vec<Process>,
    /// How requests reach the processes.
    #[serde(default)]
    pub routes: Vec<Route>,
    /// Public process ports on node ports, TCP or UDP (spec H06 decision 16). Empty for most
    /// workloads, and then not serialized, so no other workload's hash changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub l4_routes: Vec<L4Route>,
    /// The volumes processes mount (spec H13 grows the type).
    #[serde(default)]
    pub volumes: Vec<WorkloadVolume>,
    /// Scheduled or one-off commands (spec H19 grows the type).
    #[serde(default)]
    pub jobs: Vec<Job>,
    /// Other resources (by name, in the same environment) this one needs first.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// An Ever Zero render this workload serves (a `zero-site` release, decision 16): the render id
    /// the `deployments` plugin already records. Absent for every other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render: Option<RenderRef>,
    /// Kubernetes objects the kind renders itself, for an operator to run (spec 035 / H14
    /// decision 11: a database's `CloudNativePG` `Cluster`). A cluster target applies these in
    /// place of its own render of the processes, filling each `Secret`'s keys from the references
    /// its `one.ever.co/secret-refs` annotation names; a node target runs the processes and
    /// ignores them. Never a secret value; empty for every other kind (and then not serialized,
    /// so no other workload's hash changes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<Object>)]
    pub cluster_objects: Vec<serde_json::Value>,
    /// The app (by its resource's name) whose own network the processes join on a server, beside
    /// their project environment's (spec 089 / H68 decision 12): set on an app with a helper only
    /// it reaches that answers on a port, and on each resource made for that app (its needs), so
    /// the helper reaches its app and its app's needs and nothing else of the environment. A
    /// cluster ignores it. Absent for every other workload, and then not serialized, so no other
    /// workload's hash changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_network: Option<String>,
    /// The host its processes with a port answer on, on the app's own network
    /// ([`Self::app_network`]), besides their process names (spec 089 / H68 decision 12): a
    /// database made for an app sets the host of the URL its driver writes
    /// (`<resource>.<environment>.internal`), so the app's helpers, on that network alone, reach
    /// it by the address the app is given. A cluster ignores it. Absent for every other workload,
    /// and then not serialized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_host: Option<String>,
    /// The host the resource's outputs name for it inside its environment, and the process that
    /// answers there (spec 026 / H05 decision 5): an app's `internal_host`, a database's URL
    /// host, `<resource>.<environment>.internal`. A node target makes that process answer by it
    /// on the environment's network, beside its process's name; a cluster target ignores it.
    /// Set by the kinds `app` and `database`; absent for every other workload, and then not
    /// serialized, so no other workload's hash changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_host: Option<InternalHost>,
}

/// Where a resource answers inside its environment ([`Workload::internal_host`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InternalHost {
    /// The host, `<resource>.<environment>.internal`.
    pub host: String,
    /// The process that answers there: one of the workload's, with a port.
    pub process: String,
}

/// The annotation on a [`Workload::cluster_objects`] `Secret` that maps each of its keys to the
/// [`SecretRef`] (JSON) a cluster target fills it from just in time; the object itself holds no
/// value (spec 035 / H14 decision 11).
pub const SECRET_REFS_ANNOTATION: &str = "one.ever.co/secret-refs";

/// The annotation on each [`Workload::cluster_objects`] object of a database attached into an
/// existing cluster (spec 035 / H14 decision 12): the cluster's name. Such objects live in that
/// cluster's namespace, and its `Cluster` object holds only the roles to add to the cluster's.
pub const ATTACH_ANNOTATION: &str = "one.ever.co/attach-into";

/// An existing Zero render (decision 16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RenderRef {
    /// The render's id, as the deploy target reported it.
    pub render_id: String,
    /// The deploy target that holds it (`hosting`, `hosting-local`, `fake`).
    pub target: String,
}

/// One process: an image run with a command, environment and ports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Process {
    /// Unique within the workload: `[a-z][a-z0-9-]{0,40}`.
    pub name: String,
    /// The image, by digest.
    pub image: ImageRef,
    /// Overrides the image's entrypoint.
    #[serde(default)]
    pub command: Vec<String>,
    /// Arguments to the command.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables: a value, a secret reference or a resource output reference.
    #[serde(default)]
    pub env: Vec<EnvVar>,
    /// The ports the process listens on.
    #[serde(default)]
    pub ports: Vec<Port>,
    /// Health checks.
    #[serde(default)]
    pub probes: Probes,
    /// Size.
    #[serde(default)]
    pub resources: ResourceLimits,
    /// How many copies run.
    #[serde(default = "one")]
    pub replicas: u32,
    /// When a stopped process is started again.
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Volumes mounted into the process.
    #[serde(default)]
    pub mounts: Vec<Mount>,
    /// The user the process runs as (`uid`, `uid:gid` or a name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Seconds between the stop signal and the kill.
    #[serde(default = "thirty")]
    pub termination_grace_seconds: u32,
    /// Files mounted from configuration (spec H09 decision 17): plain content from a read-only
    /// file the agent writes, secret content from tmpfs. Absent when there are none, so a
    /// workload without files serialises, and hashes, exactly as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileMount>,
    /// Scaling by load (spec 028 / H07 decision 18; the names spec H26 decision 39 uses): the
    /// target keeps between `min` and `max` replicas, `replicas` is where it starts. Absent when
    /// there is no policy, so a workload without one serialises, and hashes, exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoscale: Option<Autoscale>,
    /// What the process asks of its container beyond its image, command and size (spec 026 /
    /// H05 decision 11a). Absent when it asks nothing, so a workload without options
    /// serialises, and hashes, exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeOptions>,
    /// The process never runs twice, not even while a new release replaces it (a scheduler, a
    /// migration runner): its target stops the replica before the new one starts (spec 026 / H05
    /// decision 14) and runs one at most. Absent when false, so a workload without it
    /// serialises, and hashes, exactly as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub singleton: bool,
    /// Processes of the workload that must be up before this one starts (spec 026 / H05
    /// decision 17: Compose's `depends_on`). Absent when there are none, so a workload without
    /// them serialises, and hashes, exactly as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<ProcessDependency>,
    /// Where the node reads the process's own metrics (spec 037 / H16 decision 16). Absent when
    /// it declares none, so a workload without it serialises, and hashes, exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<AppMetrics>,
    /// Who may reach the process (spec 089 / H68 decision 12): absent, every process of its
    /// project environment, as before; [`Reach::App`], only its own app (a helper beside an App
    /// document's app; [`Reach::App`] says how each kind of target keeps it). Absent when absent,
    /// so a workload without it serialises, and hashes, exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<Reach>,
}

/// Who may reach a process besides the processes of its own workload (spec 089 / H68 decision
/// 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Reach {
    /// Only its own app: on a cluster only the workload's pods are let in; on a server a process
    /// with a port joins its app's own network alone, which the app's other processes and the
    /// needs made for it join beside the environment's (one without a port has nothing to reach
    /// and stays on the environment's network).
    App,
}

impl Reach {
    /// Its name in labels and documents.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
        }
    }
}

/// A process's own metrics (spec 037 / H16 decision 16): Prometheus text format, read from
/// each replica at `http://<replica>:<port><path>` every 30 s, names prefixed `app_`, at most
/// [`AppMetrics::MAX_SERIES`] series per replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AppMetrics {
    /// The port, inside the process's network (it need not be one of `ports`).
    pub port: u16,
    /// The path, `/metrics` unless set.
    #[serde(default = "metrics_path")]
    pub path: String,
}

impl AppMetrics {
    /// The series a replica keeps; the rest are dropped and counted.
    pub const MAX_SERIES: usize = 200;

    /// What is wrong with it, as `(pointer, message)` under the field.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if self.port == 0 {
            out.push(("/port".to_owned(), "a port is 1-65535".to_owned()));
        }
        if !self.path.starts_with('/')
            || self.path.len() > 256
            || !self.path.bytes().all(|b| b.is_ascii_graphic())
        {
            out.push((
                "/path".to_owned(),
                "a path starts with `/`, has no spaces and is at most 256 characters".to_owned(),
            ));
        }
        out
    }
}

fn metrics_path() -> String {
    "/metrics".to_owned()
}

/// A process another one waits for (spec 026 / H05 decision 17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessDependency {
    /// The process, in the same workload.
    pub process: String,
    /// When it counts as up.
    #[serde(default)]
    pub condition: StartCondition,
}

/// When a process another one waits for counts as up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StartCondition {
    /// One of its replicas runs.
    #[default]
    Started,
    /// One of its replicas is ready (by its readiness probe, else running).
    Healthy,
}

/// The index of a process whose dependencies lead back to it, if any.
fn dependency_cycle(processes: &[Process]) -> Option<usize> {
    fn visits(
        processes: &[Process],
        at: usize,
        path: &mut Vec<usize>,
        done: &mut std::collections::BTreeSet<usize>,
    ) -> bool {
        if path.contains(&at) {
            return true;
        }
        if done.contains(&at) {
            return false;
        }
        path.push(at);
        for dep in &processes[at].depends_on {
            if let Some(next) = processes.iter().position(|p| p.name == dep.process)
                && visits(processes, next, path, done)
            {
                return true;
            }
        }
        path.pop();
        done.insert(at);
        false
    }
    let mut done = std::collections::BTreeSet::new();
    (0..processes.len()).find(|&i| visits(processes, i, &mut Vec::new(), &mut done))
}

/// A process's scaling policy (spec 028 / H07 decision 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Autoscale {
    /// The fewest replicas (1 or more).
    pub min: u32,
    /// The most replicas (at most [`Autoscale::MAX_REPLICAS`]).
    pub max: u32,
    /// The average CPU use, in percent of what a replica requests, the target aims for.
    #[serde(default = "seventy")]
    pub cpu_target_pct: u32,
    /// The average memory use the target aims for, when memory counts too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_target_pct: Option<u32>,
}

impl Autoscale {
    /// The most replicas a policy may ask for.
    pub const MAX_REPLICAS: u32 = 50;
}

const fn seventy() -> u32 {
    70
}

/// A file a process receives from its configuration (spec H09 decision 17), or a certificate
/// One holds (spec H06 decision 10c). Exactly one of `content`, `secret_ref` and `certificate`
/// is set ([`Workload::problems`] checks it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileMount {
    /// Where it is mounted: an absolute path.
    pub mount_path: String,
    /// Its mode (`0o444` unless set).
    pub mode: u32,
    /// Owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// Plain content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Secret content, pinned: fetched just in time and mounted from tmpfs, never stored here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<SecretRef>,
    /// The chain or the key of the certificate One holds for a host (spec H06 decision 10c):
    /// the node is sent it in its edge state and writes it on tmpfs, again on each
    /// renewal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<CertificateFile>,
}

/// The certificate a process file holds (spec H06 decision 10c).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CertificateFile {
    /// The host the certificate names (lowercase).
    pub host: String,
    /// Which part of it the file holds.
    pub part: CertificatePart,
    /// What the process gets once its files for this host are rewritten (a renewal; never before
    /// it starts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_renew: Option<OnRenew>,
}

/// How a process reloads a renewed certificate (spec H06 decision 10c). One way is
/// set; a signal is the only one for now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OnRenew {
    /// A signal to the process: `SIGHUP`, `SIGUSR1` or `SIGUSR2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

impl OnRenew {
    /// The signals a renewal may send.
    pub const SIGNALS: [&'static str; 3] = ["SIGHUP", "SIGUSR1", "SIGUSR2"];
}

/// A part of a certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CertificatePart {
    /// The chain (PEM).
    Chain,
    /// The private key (PEM).
    Key,
}

const fn one() -> u32 {
    1
}

const fn thirty() -> u32 {
    30
}

/// An image by digest (decision 14: tags are resolved at release time).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageRef {
    /// The registry host (`ghcr.io`, `registry.example.com:5000`).
    pub registry: String,
    /// The repository path (`acme/shop`).
    pub repository: String,
    /// The content digest (`sha256:<64 hex>`).
    pub digest: String,
}

impl ImageRef {
    /// The pull reference: `registry/repository@digest`.
    #[must_use]
    pub fn reference(&self) -> String {
        format!("{}/{}@{}", self.registry, self.repository, self.digest)
    }
}

/// One environment variable. Exactly one of `value`, `secret_ref` and `resource_ref` is set
/// ([`Workload::problems`] checks it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EnvVar {
    /// The variable's name.
    pub name: String,
    /// A plain, non-secret value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// A secret, by name: fetched by the agent just in time, never stored in the workload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<SecretRef>,
    /// Another resource's output (a database's URL), resolved to a secret reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<ResourceOutputRef>,
}

/// A secret by name (its value lives in the project's secrets backend).
///
/// A release made from resolved configuration (spec H09 decision 12) also **pins** where the
/// value lives: `pinned` lists the pieces the agent concatenates just in time, each plain text or
/// a secret's `(backend, address, version)`, so a rollback delivers the same versions. A reference
/// without pieces is resolved by name, as before (and serialises, and hashes, exactly as before).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretRef {
    /// The secret's name in the resource's project and environment.
    pub name: String,
    /// The pinned pieces of the value (spec H09); empty for a reference by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<SecretPiece>,
}

impl SecretRef {
    /// A reference by name only.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            pinned: Vec::new(),
        }
    }
}

/// One piece of a pinned secret value: text written in an expression, or a secret's address.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SecretPiece {
    /// Plain text (never secret: it was written in the expression or is a plain value).
    Text(String),
    /// A secret value, by address.
    Secret(SecretAddress),
}

/// Where one secret value lives (spec H09 decision 12): never the value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretAddress {
    /// The backend id (`ever`, `openbao`) or `ext:<binding id>` for an external secret manager.
    pub backend: String,
    /// The address inside the backend.
    pub address: String,
    /// The pinned version, when the backend keeps versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// An output another resource declares (spec H09 decision 8), by resource name and output name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourceOutputRef {
    /// The resource's name in the same environment.
    pub resource: String,
    /// The output (`internal_url`, `password`).
    pub output: String,
}

/// A port a process listens on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Port {
    /// Unique within the process; routes name it.
    pub name: String,
    /// 1–65535.
    pub port: u16,
    /// Transport.
    #[serde(default)]
    pub protocol: Protocol,
    /// Who can reach it.
    #[serde(default)]
    pub expose: Exposure,
}

/// A port's transport.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// TCP.
    #[default]
    Tcp,
    /// UDP.
    Udp,
}

/// Who can reach a port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Exposure {
    /// Through the edge (a route names it).
    Public,
    /// Other processes and resources of the environment.
    #[default]
    Internal,
    /// Nobody (the process itself only).
    None,
}

/// A process's health checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Probes {
    /// Passed once before the other probes start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<Probe>,
    /// Failing restarts the process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness: Option<Probe>,
    /// Failing takes the process out of its routes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<Probe>,
}

/// One health check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    /// What is checked.
    pub kind: ProbeKind,
    /// `http` and `tcp`: the port's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    /// `http`: the path (`/healthz`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `exec`: the command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Seconds between checks.
    #[serde(default = "ten")]
    pub period_seconds: u32,
    /// Seconds before one check fails.
    #[serde(default = "five")]
    pub timeout_seconds: u32,
    /// Consecutive failures before the probe fails.
    #[serde(default = "three")]
    pub failure_threshold: u32,
}

const fn ten() -> u32 {
    10
}

const fn five() -> u32 {
    5
}

const fn three() -> u32 {
    3
}

/// How a probe checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ProbeKind {
    /// An HTTP GET answered 2xx/3xx.
    Http,
    /// A TCP connection accepted.
    Tcp,
    /// A command exiting 0.
    Exec,
}

/// A process's size.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    /// CPU in thousandths of a core (0 = the target's default).
    #[serde(default)]
    pub cpu_millis: u32,
    /// Memory in MiB (0 = the target's default).
    #[serde(default)]
    pub memory_mib: u32,
    /// Scratch disk in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_mib: Option<u32>,
    /// GPUs passed through (spec 026 / H05 decision 10a): `all` or a count. Placement needs the
    /// target's `gpu` capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<GpuRequest>,
}

/// When a stopped process starts again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    /// Always.
    #[default]
    Always,
    /// Only after a failure (non-zero exit).
    OnFailure,
    /// Never.
    Never,
}

/// A volume mounted into a process (spec 034 / H13 decision 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    /// The workload volume's name.
    pub volume: String,
    /// The absolute path inside the process.
    pub path: String,
    /// Mounted read-only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
    /// A directory inside a named or bind volume to mount instead of its root: relative, without
    /// `..` (decision 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_path: Option<String>,
    /// The owner the mounted directory gets at its first attach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// The group the mounted directory gets at its first attach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// The mode the mounted directory gets at its first attach, at most `0o7777`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

impl Mount {
    /// `volume` at `path`, read-write, nothing else set.
    #[must_use]
    pub fn new(volume: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            volume: volume.into(),
            path: path.into(),
            read_only: false,
            sub_path: None,
            uid: None,
            gid: None,
            mode: None,
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// A volume of the workload (spec 034 / H13 decision 1). Its [`VolumeKind`] says which of the
/// fields below it uses; a volume written before H13 is a named one and reads, and hashes, as it
/// did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkloadVolume {
    /// Unique within the workload.
    pub name: String,
    /// What it is; `named` when absent.
    #[serde(default, skip_serializing_if = "VolumeKind::is_named")]
    pub kind: VolumeKind,
    /// Named: the `volume` resource that backs it (by name, in the same environment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Named: the requested size; tmpfs: its size (64 when absent). In MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mib: Option<u32>,
    /// Named: the `volume` resource's id (`res_…`), filled when the release resolves the name;
    /// a target names the data `ever-<volume_id>` (spec H05 decision 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    /// Bind: the host path (BYO nodes only, decision 12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    /// Bind: every mount of it is read-only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
    /// File: the files, at paths relative to where it is mounted (decision 14).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileItem>,
    /// Tmpfs: where it lives; `memory` when absent (decision 13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<TmpfsMedium>,
    /// Named: the node pool, or the Kubernetes storage class (decision 7); the target's default
    /// when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// Named: who may mount it at once; `node` when absent (decision 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<crate::volume_target::VolumeAccess>,
    /// Named: one volume per replica of its single consumer (decision 5).
    #[serde(default, skip_serializing_if = "is_false")]
    pub per_replica: bool,
    /// Named: encryption at rest (decisions 19-23); none when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<Encryption>,
    /// Named: IO limits (decision 11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_limits: Option<IoLimits>,
}

/// Encryption a named volume asks for (decisions 19-23).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    /// Encrypted where the target can; a Kubernetes class that is not warns.
    Wanted,
    /// Encrypted, or refused at placement.
    Required,
}

/// A named volume's IO limits (decision 11): each absent one is unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct IoLimits {
    /// Reads, MB per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_mbps: Option<u32>,
    /// Writes, MB per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_mbps: Option<u32>,
    /// Read operations per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_iops: Option<u32>,
    /// Write operations per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_iops: Option<u32>,
}

impl IoLimits {
    /// Whether any limit is set.
    #[must_use]
    pub const fn any(&self) -> bool {
        self.read_mbps.is_some()
            || self.write_mbps.is_some()
            || self.read_iops.is_some()
            || self.write_iops.is_some()
    }
}

impl WorkloadVolume {
    /// A named volume: `resource` backs it, or the workload's own resource when `None`.
    #[must_use]
    pub fn named(name: impl Into<String>, resource: Option<String>, size_mib: Option<u32>) -> Self {
        Self {
            name: name.into(),
            kind: VolumeKind::Named,
            resource,
            size_mib,
            volume_id: None,
            host_path: None,
            read_only: false,
            files: Vec::new(),
            medium: None,
            class: None,
            access: None,
            per_replica: false,
            encryption: None,
            io_limits: None,
        }
    }

    /// The name of a named volume's data on a target (spec H05 decision 4): `ever-<volume_id>`
    /// once the release resolved it, else `ever-<resource>-<name>` for a volume that lives inline
    /// in `resource` (`res_â€¦`, the subject's). `None` for the other kinds, which hold no data.
    #[must_use]
    pub fn data_name(&self, resource: &str) -> Option<String> {
        if self.kind != VolumeKind::Named {
            return None;
        }
        Some(match &self.volume_id {
            Some(id) => crate::volume_target::VolumeRef::engine_name(id, None),
            None => format!("ever-{resource}-{}", self.name),
        })
    }

    /// Takes the settings of the `volume` resource this named volume stands for (its compiled
    /// volume), keeping its own name: what a consumer's workload carries, so its target and its
    /// placement see the volume as it is (decision 4).
    pub fn take_settings(&mut self, volume_id: &str, of: &Self) {
        self.volume_id = Some(volume_id.to_owned());
        self.size_mib = of.size_mib;
        self.class.clone_from(&of.class);
        self.access = of.access;
        self.per_replica = of.per_replica;
        self.encryption = of.encryption;
        self.io_limits = of.io_limits;
    }

    /// The tmpfs size in MiB ([`TMPFS_DEFAULT_MIB`] when unset).
    #[must_use]
    pub fn tmpfs_size_mib(&self) -> u32 {
        self.size_mib.unwrap_or(TMPFS_DEFAULT_MIB)
    }
}

/// A tmpfs volume's size when none is given (decision 1).
pub const TMPFS_DEFAULT_MIB: u32 = 64;

/// The largest file a file volume holds (spec H09's limit): 1 MiB.
pub const FILE_MAX_BYTES: usize = 1024 * 1024;

/// The most a file volume holds in all (spec H09's limit): 16 MiB.
pub const FILES_MAX_BYTES: usize = 16 * 1024 * 1024;

/// The four kinds of workload volume (decision 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VolumeKind {
    /// A `volume` resource: data that outlives every consumer.
    #[default]
    Named,
    /// A host path (BYO nodes only).
    Bind,
    /// Files from configuration, read-only and fixed per release.
    File,
    /// Scratch space removed with the container.
    Tmpfs,
}

impl VolumeKind {
    /// Whether it is [`VolumeKind::Named`] (the default, left out when serialising).
    #[must_use]
    pub const fn is_named(&self) -> bool {
        matches!(self, Self::Named)
    }

    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Named => "named",
            Self::Bind => "bind",
            Self::File => "file",
            Self::Tmpfs => "tmpfs",
        }
    }
}

/// Where a tmpfs volume lives (decision 13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TmpfsMedium {
    /// RAM, counted against the process's memory limit.
    #[default]
    Memory,
    /// Scratch disk removed with the container.
    Disk,
}

/// One file of a file volume (decision 14). Exactly one of `content` and `secret_ref` is set:
/// configuration values and literals are resolved into `content` before the workload exists
/// (spec H01 decision 14); secret content stays a reference the target fetches just in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileItem {
    /// Where, relative to the mount path (`conf.d/site.conf`): no leading `/`, no `..`.
    pub path: String,
    /// Its mode (`0o444` when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// Plain content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Secret content, pinned: fetched just in time and mounted from tmpfs, never stored here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<SecretRef>,
}

/// A scheduled or one-off command in one of the workload's images (spec 040 decision 3).
///
/// It runs with its template process's image, variables, secrets, mounts, network, user and
/// limits, each overridable here. Every field but `name`, `process` and the command has a
/// default, so a job written before these fields existed reads as it did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Job {
    /// Unique within the workload: `^[a-z][a-z0-9-]{0,40}$`.
    pub name: String,
    /// The process whose image, environment and mounts the job runs with.
    pub process: String,
    /// The command, exec form. Exactly one of `command` and `shell` is given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// A script run by an interpreter, for images without an exec-form entry point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<JobShell>,
    /// Arguments after the command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Variables set or replaced for the job only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_overrides: Vec<EnvVar>,
    /// The template process's mounts the job gets, by volume name; absent: all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounts: Option<Vec<String>>,
    /// A cron expression (the schedule contract's grammar); absent for a job that runs only when
    /// asked. The jobs plugin checks the expression and the zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// The IANA zone the schedule is read in (absent: the workspace's, else UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// What an occurrence does while a run is still going.
    #[serde(default, skip_serializing_if = "JobConcurrency::is_forbid")]
    pub concurrency: JobConcurrency,
    /// How late an occurrence may start before it is `missed`, in seconds (300).
    #[serde(
        default = "job_starting_deadline",
        skip_serializing_if = "is_job_starting_deadline"
    )]
    pub starting_deadline_s: u32,
    /// How long a run may take before it is stopped, in seconds (3,600; at most 86,400).
    #[serde(
        default = "job_active_deadline",
        skip_serializing_if = "is_job_active_deadline"
    )]
    pub active_deadline_s: u32,
    /// Further attempts after a failed one (0; at most 10).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
    /// The wait before each further attempt: `base_s × 2^n`, capped at `max_s`.
    #[serde(default, skip_serializing_if = "JobBackoff::is_default")]
    pub backoff: JobBackoff,
    /// Limits for the job (absent: the template process's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceLimits>,
    /// Where the command runs: a container of its own, or inside a ready replica.
    #[serde(default, skip_serializing_if = "JobMode::is_container")]
    pub mode: JobMode,
    /// How much run history is kept.
    #[serde(default, skip_serializing_if = "JobKeep::is_default")]
    pub keep: JobKeep,
    /// Failed runs in a row that suspend the job (0: never).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_consecutive_failures: u32,
    /// A succeeded run is announced too (`job.succeeded`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub notify_on_success: bool,
}

/// The most jobs one workload holds.
pub const MAX_JOBS: usize = 50;
/// The longest `active_deadline_s`: a day.
pub const MAX_JOB_ACTIVE_DEADLINE_S: u32 = 86_400;
/// The most further attempts.
pub const MAX_JOB_RETRIES: u32 = 10;
/// The longest shell script, in bytes.
pub const MAX_JOB_SCRIPT_BYTES: usize = 16 * 1024;

const fn job_starting_deadline() -> u32 {
    300
}
#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_job_starting_deadline(v: &u32) -> bool {
    *v == 300
}
const fn job_active_deadline() -> u32 {
    3_600
}
#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_job_active_deadline(v: &u32) -> bool {
    *v == 3_600
}
#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// A job's script and the interpreter that runs it (`sh -c <script>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct JobShell {
    /// `sh` or `bash`.
    #[serde(default)]
    pub interpreter: JobInterpreter,
    /// At most 16 KiB.
    pub script: String,
}

/// The interpreter of a job's script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum JobInterpreter {
    /// `/bin/sh`.
    #[default]
    Sh,
    /// `bash`.
    Bash,
}

impl JobShell {
    /// The exec-form command that runs the script.
    #[must_use]
    pub fn command(&self) -> Vec<String> {
        let interpreter = match self.interpreter {
            JobInterpreter::Sh => "sh",
            JobInterpreter::Bash => "bash",
        };
        vec![interpreter.to_owned(), "-c".to_owned(), self.script.clone()]
    }
}

/// What an occurrence does while a run of the job is still going (spec 040 decision 11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum JobConcurrency {
    /// It is recorded `skipped`.
    #[default]
    Forbid,
    /// It runs beside the other.
    Allow,
    /// The running one is stopped (`replaced`) and it runs.
    Replace,
}

impl JobConcurrency {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_forbid(&self) -> bool {
        *self == Self::Forbid
    }
}

/// The wait before each further attempt: `base_s × 2^n`, capped at `max_s`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct JobBackoff {
    /// Seconds before the first further attempt (10).
    #[serde(default = "backoff_base")]
    pub base_s: u32,
    /// The longest wait (600).
    #[serde(default = "backoff_max")]
    pub max_s: u32,
}

const fn backoff_base() -> u32 {
    10
}
const fn backoff_max() -> u32 {
    600
}

impl Default for JobBackoff {
    fn default() -> Self {
        Self {
            base_s: backoff_base(),
            max_s: backoff_max(),
        }
    }
}

impl JobBackoff {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The wait before attempt `n` (0 for the first further attempt), in seconds.
    #[must_use]
    pub fn wait_s(&self, n: u32) -> u32 {
        let factor = 2_u32.checked_pow(n).unwrap_or(u32::MAX);
        self.base_s.saturating_mul(factor).min(self.max_s)
    }
}

/// Where a job's command runs (spec 040 decision 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum JobMode {
    /// A container of its own from the template process's image.
    #[default]
    Container,
    /// Inside a ready replica of the template process.
    Exec,
}

impl JobMode {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    pub(crate) fn is_container(&self) -> bool {
        *self == Self::Container
    }
}

/// How much of a job's run history is kept: the last `runs` runs or `days` days, whichever keeps
/// more (failed runs 90 days).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct JobKeep {
    /// Runs (100).
    #[serde(default = "keep_runs")]
    pub runs: u32,
    /// Days (30).
    #[serde(default = "keep_days")]
    pub days: u32,
}

const fn keep_runs() -> u32 {
    100
}
const fn keep_days() -> u32 {
    30
}

impl Default for JobKeep {
    fn default() -> Self {
        Self {
            runs: keep_runs(),
            days: keep_days(),
        }
    }
}

impl JobKeep {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Job {
    /// A job of `process` running `command`, every other field at its default.
    #[must_use]
    pub fn new(name: impl Into<String>, process: impl Into<String>, command: Vec<String>) -> Self {
        Self {
            name: name.into(),
            process: process.into(),
            command,
            shell: None,
            args: Vec::new(),
            env_overrides: Vec::new(),
            mounts: None,
            schedule: None,
            timezone: None,
            concurrency: JobConcurrency::Forbid,
            starting_deadline_s: job_starting_deadline(),
            active_deadline_s: job_active_deadline(),
            retries: 0,
            backoff: JobBackoff::default(),
            resources: None,
            mode: JobMode::Container,
            keep: JobKeep::default(),
            max_consecutive_failures: 0,
            notify_on_success: false,
        }
    }

    /// The exec-form command the job runs: `command` and `args`, or the shell's.
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        let mut argv = match &self.shell {
            Some(shell) => shell.command(),
            None => self.command.clone(),
        };
        argv.extend(self.args.iter().cloned());
        argv
    }
}

/// What is wrong with one job, as `(pointer below the job, message)` (spec 040 decision 3). The
/// schedule's expression and zone are the jobs plugin's to check: the schedule contract sits on
/// the same tier as this one.
fn job_problems(job: &Job, process: Option<&Process>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut push = |pointer: &str, message: String| out.push((pointer.to_owned(), message));
    let name_ok = {
        let mut chars = job.name.chars();
        chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && job.name.len() <= 41
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    if !name_ok {
        push(
            "/name",
            "a job name is a lower-case letter, then up to 40 lower-case letters, digits or `-`"
                .into(),
        );
    }
    match (&job.shell, job.command.is_empty()) {
        (Some(_), false) => push("/command", "give `command` or `shell`, not both".into()),
        (None, true) => push("/command", "give `command` or `shell`".into()),
        _ => {}
    }
    if let Some(shell) = &job.shell {
        if shell.script.trim().is_empty() {
            push("/shell/script", "the script is empty".into());
        }
        if shell.script.len() > MAX_JOB_SCRIPT_BYTES {
            push("/shell/script", "a script is at most 16 KiB".into());
        }
    }
    if job.active_deadline_s == 0 || job.active_deadline_s > MAX_JOB_ACTIVE_DEADLINE_S {
        push(
            "/active_deadline_s",
            format!("between 1 and {MAX_JOB_ACTIVE_DEADLINE_S} seconds"),
        );
    }
    if job.retries > MAX_JOB_RETRIES {
        push("/retries", format!("at most {MAX_JOB_RETRIES}"));
    }
    if job.backoff.base_s == 0 || job.backoff.max_s < job.backoff.base_s {
        push(
            "/backoff",
            "`base_s` is at least 1 and `max_s` at least `base_s`".into(),
        );
    }
    if job.keep.runs == 0 || job.keep.days == 0 {
        push("/keep", "keep at least one run and one day".into());
    }
    if let (Some(mounts), Some(process)) = (&job.mounts, process) {
        for (m, volume) in mounts.iter().enumerate() {
            if !process.mounts.iter().any(|pm| &pm.volume == volume) {
                push(
                    &format!("/mounts/{m}"),
                    format!("process `{}` mounts no volume `{volume}`", process.name),
                );
            }
        }
    }
    if job.schedule.as_deref().is_some_and(|c| c.trim().is_empty()) {
        push(
            "/schedule",
            "an empty schedule: leave it out to run only when asked".into(),
        );
    }
    if job.timezone.is_some() && job.schedule.is_none() {
        push("/timezone", "a time zone without a schedule".into());
    }
    // Inside a replica (spec 040 decision 16): the replica's limits, mounts and secrets.
    if job.mode == JobMode::Exec {
        if job.resources.is_some() {
            push(
                "/resources",
                "a job inside a replica counts against the replica's limits".into(),
            );
        }
        if job.mounts.is_some() {
            push(
                "/mounts",
                "a job inside a replica has the replica's mounts".into(),
            );
        }
        if job.env_overrides.iter().any(|e| e.value.is_none()) {
            push(
                "/env_overrides",
                "a job inside a replica sets plain values; the replica has its secrets".into(),
            );
        }
    }
    out
}

/// How requests reach a process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// Unique within the workload.
    pub name: String,
    /// The hosts it answers (empty: the generated host only).
    #[serde(default)]
    pub hosts: Vec<String>,
    /// The path prefix (`/`).
    #[serde(default = "root")]
    pub path: String,
    /// The process it reaches.
    pub process: String,
    /// The process's port, by name.
    pub port: String,
    /// Server-sent events: no response buffering, long timeouts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sse: bool,
    /// The largest request body accepted, in bytes (absent: the edge's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_limit: Option<u64>,
    /// Who may reach it.
    #[serde(default)]
    pub auth: RouteAuth,
    /// The path prefix is removed before the process sees the path (spec H06 decision 4).
    #[serde(default, skip_serializing_if = "is_false")]
    pub strip_prefix: bool,
    /// A prefix added before the process sees the path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_prefix: Option<String>,
    /// How the edge talks to the process (`http`, `h2c`, `grpc`).
    #[serde(default, skip_serializing_if = "RouteProtocol::is_http")]
    pub protocol: RouteProtocol,
    /// WebSocket upgrades (on unless turned off).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub websocket: bool,
    /// Read, write and idle timeouts, in seconds (each 60 when absent; SSE writes 3600).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<RouteTimeouts>,
    /// gzip and zstd responses (on when absent; never with SSE).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<bool>,
    /// Header changes on the way in and out.
    #[serde(default, skip_serializing_if = "RouteHeaders::is_empty")]
    pub headers: RouteHeaders,
    /// Path redirects, answered by the edge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirects: Vec<RouteRedirect>,
    /// The client ranges let in (CIDRs); everyone when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ip_allow: Vec<String>,
    /// Paths that skip `auth` (webhooks, health), by prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_paths: Vec<String>,
    /// A rate limit per caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RouteRateLimit>,
    /// The pages the edge answers 502, 503 and 504 with instead of its own (HTML, each at most
    /// [`ERROR_PAGE_MAX`] bytes), versioned with the release. A code without one gets the
    /// installation's default (spec H06 decision 7a).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub error_pages: BTreeMap<u16, String>,
    /// Which requests are kept as `request` records (spec 037 / H16 decision 21; `sampled`
    /// unless set, absent from the hash then).
    #[serde(default, skip_serializing_if = "RouteAccessLog::is_sampled")]
    pub access_log: RouteAccessLog,
}

/// Which of a route's requests are kept as `request` records (spec 037 / H16 decision 21). The
/// traffic minutes count every request whatever this says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RouteAccessLog {
    /// Every request.
    Full,
    /// Every answer of 400 or more, and one in ten of the rest past 10 requests a second.
    #[default]
    Sampled,
    /// None.
    Off,
}

impl RouteAccessLog {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    const fn is_sampled(&self) -> bool {
        matches!(self, Self::Sampled)
    }
}

/// The statuses a route's `error_pages` may replace (spec H06 decision 4).
pub const ERROR_PAGE_CODES: [u16; 3] = [502, 503, 504];

/// The largest error page, in bytes.
pub const ERROR_PAGE_MAX: usize = 65_536;

fn root() -> String {
    "/".to_owned()
}

const fn yes() -> bool {
    true
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_true(value: &bool) -> bool {
    *value
}

/// How the edge talks to a route's process (spec H06 decision 4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RouteProtocol {
    /// HTTP/1.1.
    #[default]
    Http,
    /// Cleartext HTTP/2.
    H2c,
    /// gRPC (cleartext HTTP/2).
    Grpc,
}

impl RouteProtocol {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    const fn is_http(&self) -> bool {
        matches!(self, Self::Http)
    }
}

/// A route's timeouts, in seconds (each 1 to 86 400; 60 when absent).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteTimeouts {
    /// Reading the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<u32>,
    /// Writing the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<u32>,
    /// An idle connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<u32>,
}

/// A route's header changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteHeaders {
    /// Set on the request the process gets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub request_set: BTreeMap<String, String>,
    /// Set on the response.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_set: BTreeMap<String, String>,
    /// Removed from the response.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_remove: Vec<String>,
}

impl RouteHeaders {
    /// No change.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.request_set.is_empty()
            && self.response_set.is_empty()
            && self.response_remove.is_empty()
    }
}

/// A path redirect the edge answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteRedirect {
    /// The exact path redirected.
    pub from_path: String,
    /// Where to: a path, or an absolute `http(s)://` URL.
    pub to: String,
    /// 301, 302, 307 or 308 (the default).
    #[serde(default = "permanent")]
    pub status: u16,
}

const fn permanent() -> u16 {
    308
}

/// A route's rate limit per caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteRateLimit {
    /// Requests per minute per caller (1 to 1 000 000).
    pub requests_per_minute: u32,
    /// The burst above it.
    #[serde(default)]
    pub burst: u32,
    /// Who counts as one caller: `ip` (the default), or `header:<name>`.
    #[serde(default = "by_ip")]
    pub key: String,
}

fn by_ip() -> String {
    "ip".to_owned()
}

/// A public process port on a node port (spec H06 decision 16): the node's edge forwards the
/// port's transport (TCP or UDP, the port's `protocol`) to the process. One allocates the node
/// port from the node's range unless the route asks for one; TLS routes asking for the same node
/// port share it, told apart by their SNI names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct L4Route {
    /// Unique among the workload's routes, HTTP and layer 4.
    pub name: String,
    /// The process it reaches.
    pub process: String,
    /// The process's port, by name: exposed `public`.
    pub port: String,
    /// The node port asked for (1024–65535); allocated from the node's range when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_port: Option<u16>,
    /// TLS at the edge (TCP only): none, terminated with the names' certificate, or passed
    /// through to the process (which then holds the certificate).
    #[serde(default, skip_serializing_if = "L4RouteTls::is_none")]
    pub tls: L4RouteTls,
    /// A TLS route's SNI names, as a route's hosts: its generated host always, and these once
    /// verified and bound to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// The client addresses or ranges allowed (`203.0.113.0/24`); empty allows every client.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ip_allow: Vec<String>,
    /// The PROXY protocol header the edge sends the process first (TCP only).
    #[serde(default, skip_serializing_if = "L4ProxyProtocol::is_none")]
    pub proxy_protocol: L4ProxyProtocol,
    /// The edge's own check of each replica.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<L4RouteHealth>,
}

/// TLS on a layer-4 route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum L4RouteTls {
    /// Bytes as they come.
    #[default]
    None,
    /// The edge ends TLS with the names' certificate and forwards plain bytes.
    Terminate,
    /// The edge reads the SNI name and forwards the TLS bytes as they are.
    Passthrough,
}

impl L4RouteTls {
    /// No TLS.
    #[must_use]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// The PROXY protocol header a layer-4 route sends upstream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum L4ProxyProtocol {
    /// None.
    #[default]
    None,
    /// Version 1 (text).
    V1,
    /// Version 2 (binary).
    V2,
}

impl L4ProxyProtocol {
    /// No header.
    #[must_use]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// A layer-4 route's health check: a connection, or an HTTP `GET` of `http_path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct L4RouteHealth {
    /// An HTTP check's path (`/healthz`); a TCP connection without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_path: Option<String>,
    /// Seconds between checks (1 to 3 600).
    #[serde(default = "ten")]
    pub interval_s: u32,
    /// Seconds a check may take (1 to 3 600).
    #[serde(default = "five")]
    pub timeout_s: u32,
    /// Passes in a row before a replica takes connections again.
    #[serde(default = "two")]
    pub healthy: u32,
    /// Failures in a row before it is taken out.
    #[serde(default = "three")]
    pub unhealthy: u32,
}

const fn two() -> u32 {
    2
}

/// An SNI name: lowercase labels of letters, digits and hyphens, a leading `*.` allowed.
fn sni_name(name: &str) -> bool {
    let labels = name.strip_prefix("*.").unwrap_or(name);
    name.len() <= 253
        && labels.contains('.')
        && labels.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The problems of the workload's layer-4 routes (spec H06 decision 16), each at its pointer: what
/// a route reaches, its node port, what TLS, SNI names and the PROXY protocol need, its allow-list
/// and health.
fn l4_route_problems(workload: &Workload) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    for (r, route) in workload.l4_routes.iter().enumerate() {
        let at = format!("/l4_routes/{r}");
        let port = l4_reach_problems(workload, r, &at, &mut out);
        l4_option_problems(route, port, &at, &mut out);
        l4_shared_port_problems(workload, r, port, &at, &mut out);
    }
    out
}

/// The process port `route` reaches, if both exist.
fn l4_port<'a>(workload: &'a Workload, route: &L4Route) -> Option<&'a Port> {
    workload
        .processes
        .iter()
        .find(|p| p.name == route.process)?
        .ports
        .iter()
        .find(|p| p.name == route.port)
}

/// What is said of a helper only its app's own processes reach (spec 089 / H68 decision 12).
fn app_alone(p: &Process) -> String {
    format!("only the app's own processes reach `{}` (`reach`)", p.name)
}

/// Route `r`'s name, and the public process port it reaches (returned when it exists).
fn l4_reach_problems<'a>(
    workload: &'a Workload,
    r: usize,
    at: &str,
    out: &mut Vec<WorkloadProblem>,
) -> Option<&'a Port> {
    let route = &workload.l4_routes[r];
    if !valid_name(&route.name) {
        out.push(problem(
            format!("{at}/name"),
            format!("`{}` is not a name ([a-z][a-z0-9-]{{0,40}})", route.name),
        ));
    }
    if workload.routes.iter().any(|h| h.name == route.name)
        || workload.l4_routes[..r].iter().any(|o| o.name == route.name)
    {
        out.push(problem(
            format!("{at}/name"),
            format!("another route is called `{}`", route.name),
        ));
    }
    let Some(process) = workload.processes.iter().find(|p| p.name == route.process) else {
        out.push(problem(
            format!("{at}/process"),
            format!("no process `{}`", route.process),
        ));
        return None;
    };
    if process.reach.is_some() {
        out.push(problem(
            format!("{at}/process"),
            format!("{}, so no route goes to it", app_alone(process)),
        ));
    }
    let port = l4_port(workload, route);
    match port {
        None => out.push(problem(
            format!("{at}/port"),
            format!("process `{}` has no port `{}`", process.name, route.port),
        )),
        Some(port) if port.expose != Exposure::Public => out.push(problem(
            format!("{at}/port"),
            format!(
                "port `{}` of process `{}` is not exposed `public`",
                route.port, process.name
            ),
        )),
        Some(_) => {}
    }
    port
}

/// `route`'s node port, TLS, SNI names, PROXY protocol, allow-list and health check, at `at`
/// (`port`: the process port it reaches, when known).
fn l4_option_problems(
    route: &L4Route,
    port: Option<&Port>,
    at: &str,
    out: &mut Vec<WorkloadProblem>,
) {
    if route.node_port.is_some_and(|n| n < 1024) {
        out.push(problem(
            format!("{at}/node_port"),
            "a node port is 1024-65535",
        ));
    }
    let tls = !route.tls.is_none();
    if port.is_some_and(|p| p.protocol == Protocol::Udp) {
        if tls {
            out.push(problem(format!("{at}/tls"), "TLS is for TCP ports"));
        }
        if !route.proxy_protocol.is_none() {
            out.push(problem(
                format!("{at}/proxy_protocol"),
                "the PROXY protocol is for TCP ports",
            ));
        }
    }
    if !tls && !route.hosts.is_empty() {
        out.push(problem(
            format!("{at}/hosts"),
            "SNI names need TLS (`terminate` or `passthrough`)",
        ));
    }
    for (h, host) in route.hosts.iter().enumerate() {
        if !sni_name(host) {
            out.push(problem(
                format!("{at}/hosts/{h}"),
                format!("`{host}` is not a host name"),
            ));
        } else if route.hosts[..h].contains(host) {
            out.push(problem(
                format!("{at}/hosts/{h}"),
                format!("`{host}` is listed twice"),
            ));
        }
    }
    for (i, range) in route.ip_allow.iter().enumerate() {
        if !valid_cidr(range) {
            out.push(problem(
                format!("{at}/ip_allow/{i}"),
                format!("`{range}` is not an address or a range"),
            ));
        }
    }
    let Some(health) = &route.health else {
        return;
    };
    for (name, value) in [
        ("interval_s", health.interval_s),
        ("timeout_s", health.timeout_s),
    ] {
        if value == 0 || value > 3_600 {
            out.push(problem(format!("{at}/health/{name}"), "1 to 3 600 seconds"));
        }
    }
    for (name, value) in [("healthy", health.healthy), ("unhealthy", health.unhealthy)] {
        if value == 0 || value > 100 {
            out.push(problem(format!("{at}/health/{name}"), "1 to 100 checks"));
        }
    }
    if health
        .http_path
        .as_ref()
        .is_some_and(|p| !p.starts_with('/') || has_control(p))
    {
        out.push(problem(
            format!("{at}/health/http_path"),
            "an HTTP check's path starts with `/`",
        ));
    }
}

/// Route `r` asking for a node port an earlier route of the workload asks for too (same
/// transport): only TLS routes share one, each with SNI names of its own.
fn l4_shared_port_problems(
    workload: &Workload,
    r: usize,
    port: Option<&Port>,
    at: &str,
    out: &mut Vec<WorkloadProblem>,
) {
    let route = &workload.l4_routes[r];
    let Some(n) = route.node_port else {
        return;
    };
    let protocol = port.map(|p| p.protocol);
    for other in &workload.l4_routes[..r] {
        if other.node_port != Some(n) || l4_port(workload, other).map(|p| p.protocol) != protocol {
            continue;
        }
        if route.tls.is_none() || other.tls.is_none() {
            out.push(problem(
                format!("{at}/node_port"),
                format!(
                    "node port {n} is also route `{}`'s: only TLS routes share a port, by SNI \
                     name",
                    other.name
                ),
            ));
        } else if let Some(host) = route.hosts.iter().find(|h| other.hosts.contains(h)) {
            out.push(problem(
                format!("{at}/hosts"),
                format!("`{host}` is also route `{}`'s on node port {n}", other.name),
            ));
        }
    }
}

/// The problems of a route's options (spec H06 decision 4), each at its pointer under `at`.
fn route_option_problems(at: &str, route: &Route) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    if route
        .add_prefix
        .as_ref()
        .is_some_and(|p| !p.starts_with('/') || has_control(p))
    {
        out.push(problem(
            format!("{at}/add_prefix"),
            "an added prefix starts with `/`",
        ));
    }
    if let Some(t) = &route.timeouts {
        for (name, value) in [("read", t.read), ("write", t.write), ("idle", t.idle)] {
            if value.is_some_and(|s| s == 0 || s > 86_400) {
                out.push(problem(
                    format!("{at}/timeouts/{name}"),
                    "a timeout is 1 to 86400 seconds",
                ));
            }
        }
    }
    match &route.auth {
        RouteAuth::Basic {
            users_secret_ref: None,
        } => out.push(problem(
            format!("{at}/auth/basic/users_secret_ref"),
            "a basic gate names the secret holding its users",
        )),
        RouteAuth::Oidc(gate) => out.extend(oidc_gate_problems(at, gate)),
        RouteAuth::Platform { roles } => {
            for (i, role) in roles.iter().enumerate() {
                if role.is_empty() || role.len() > 64 || has_control(role) {
                    out.push(problem(
                        format!("{at}/auth/platform/roles/{i}"),
                        "a role is a name",
                    ));
                }
            }
        }
        RouteAuth::App if !route.public_paths.is_empty() => out.push(problem(
            format!("{at}/public_paths"),
            "what an app opens to everybody is in the app gateway's policy, not in the release",
        )),
        _ => {}
    }
    if route.public_paths.len() > 64 {
        out.push(problem(
            format!("{at}/public_paths"),
            "at most 64 public paths",
        ));
    }
    for (i, path) in route.public_paths.iter().enumerate() {
        if !path.starts_with('/') || has_control(path) {
            out.push(problem(
                format!("{at}/public_paths/{i}"),
                "a public path starts with `/`",
            ));
        }
    }
    out.extend(header_problems(at, &route.headers));
    out.extend(redirect_problems(at, &route.redirects));
    if route.ip_allow.len() > 64 {
        out.push(problem(format!("{at}/ip_allow"), "at most 64 ranges"));
    }
    for (i, range) in route.ip_allow.iter().enumerate() {
        if !valid_cidr(range) {
            out.push(problem(
                format!("{at}/ip_allow/{i}"),
                format!("`{range}` is not an address or a CIDR range"),
            ));
        }
    }
    if let Some(limit) = &route.rate_limit {
        out.extend(rate_limit_problems(at, limit));
    }
    for (code, page) in &route.error_pages {
        if !ERROR_PAGE_CODES.contains(code) {
            out.push(problem(
                format!("{at}/error_pages/{code}"),
                "error pages are for 502, 503 and 504",
            ));
        } else if page.trim().is_empty() || page.len() > ERROR_PAGE_MAX {
            out.push(problem(
                format!("{at}/error_pages/{code}"),
                format!("an error page is 1 to {ERROR_PAGE_MAX} bytes"),
            ));
        }
    }
    out
}

fn problem(pointer: String, message: impl Into<String>) -> WorkloadProblem {
    WorkloadProblem {
        pointer,
        message: message.into(),
    }
}

/// A route's `oidc` gate: an `http(s)` issuer, a client id, a variable name for the
/// secret, and at least one address or group let in.
fn oidc_gate_problems(at: &str, gate: &OidcGate) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    let at = format!("{at}/auth/oidc");
    let issuer_ok = (gate.issuer.starts_with("https://") || gate.issuer.starts_with("http://"))
        && gate.issuer.len() <= 512
        && !gate.issuer.contains(char::is_whitespace)
        && !has_control(&gate.issuer);
    if !issuer_ok {
        out.push(problem(
            format!("{at}/issuer"),
            "the issuer is an https URL",
        ));
    }
    if gate.client_id.trim().is_empty()
        || gate.client_id.len() > 255
        || has_control(&gate.client_id)
    {
        out.push(problem(
            format!("{at}/client_id"),
            "the client id is one line",
        ));
    }
    if gate.client_secret.as_deref().is_some_and(|name| {
        name.is_empty()
            || name.len() > 128
            || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }) {
        out.push(problem(
            format!("{at}/client_secret"),
            "the client secret names a variable of the configuration",
        ));
    }
    if gate.allowed_emails.is_empty() && gate.allowed_groups.is_empty() {
        out.push(problem(
            at.clone(),
            "an oidc gate lets in at least one address, domain or group",
        ));
    }
    if gate.allowed_emails.len() > 256 || gate.allowed_groups.len() > 64 {
        out.push(problem(at.clone(), "at most 256 addresses and 64 groups"));
    }
    for (i, email) in gate.allowed_emails.iter().enumerate() {
        let ok = email.len() <= 254
            && !email.contains(char::is_whitespace)
            && email.find('@').is_some_and(|at| at + 1 < email.len());
        if !ok {
            out.push(problem(
                format!("{at}/allowed_emails/{i}"),
                "an address, or `@domain` for a whole domain",
            ));
        }
    }
    for (i, group) in gate.allowed_groups.iter().enumerate() {
        if group.is_empty() || group.len() > 255 || has_control(group) {
            out.push(problem(
                format!("{at}/allowed_groups/{i}"),
                "a group is a name",
            ));
        }
    }
    out
}

/// A route's header changes: token names, values on one line, at most 64 in all.
fn header_problems(at: &str, h: &RouteHeaders) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    if h.request_set.len() + h.response_set.len() + h.response_remove.len() > 64 {
        out.push(problem(
            format!("{at}/headers"),
            "at most 64 header changes",
        ));
    }
    for (side, set) in [
        ("request_set", &h.request_set),
        ("response_set", &h.response_set),
    ] {
        for (name, value) in set {
            if !header_name(name) || has_control(value) {
                out.push(problem(
                    format!("{at}/headers/{side}/{name}"),
                    "a header is a token name and a value on one line",
                ));
            }
        }
    }
    for (i, name) in h.response_remove.iter().enumerate() {
        if !header_name(name) {
            out.push(problem(
                format!("{at}/headers/response_remove/{i}"),
                "a header name is a token",
            ));
        }
    }
    out
}

/// A route's redirects: from a path, once, to a path or an http(s) URL, with a redirect status.
fn redirect_problems(at: &str, redirects: &[RouteRedirect]) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    if redirects.len() > 64 {
        out.push(problem(format!("{at}/redirects"), "at most 64 redirects"));
    }
    for (i, r) in redirects.iter().enumerate() {
        let to_ok =
            (r.to.starts_with('/') || r.to.starts_with("https://") || r.to.starts_with("http://"))
                && !r.to.contains(char::is_whitespace)
                && !has_control(&r.to);
        if !r.from_path.starts_with('/') || has_control(&r.from_path) {
            out.push(problem(
                format!("{at}/redirects/{i}/from_path"),
                "a redirect's path starts with `/`",
            ));
        }
        if !to_ok {
            out.push(problem(
                format!("{at}/redirects/{i}/to"),
                "a redirect goes to a path or an http(s) URL",
            ));
        }
        if ![301, 302, 307, 308].contains(&r.status) {
            out.push(problem(
                format!("{at}/redirects/{i}/status"),
                "a redirect's status is 301, 302, 307 or 308",
            ));
        }
        if redirects[..i].iter().any(|o| o.from_path == r.from_path) {
            out.push(problem(
                format!("{at}/redirects/{i}/from_path"),
                format!("`{}` is redirected twice", r.from_path),
            ));
        }
    }
    out
}

/// A route's rate limit: bounded, counted by `ip` or by a header.
fn rate_limit_problems(at: &str, limit: &RouteRateLimit) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    if limit.requests_per_minute == 0 || limit.requests_per_minute > 1_000_000 {
        out.push(problem(
            format!("{at}/rate_limit/requests_per_minute"),
            "1 to 1000000 requests per minute",
        ));
    }
    if limit.burst > 1_000_000 {
        out.push(problem(
            format!("{at}/rate_limit/burst"),
            "a burst of at most 1000000",
        ));
    }
    let key_ok = limit.key == "ip" || limit.key.strip_prefix("header:").is_some_and(header_name);
    if !key_ok {
        out.push(problem(
            format!("{at}/rate_limit/key"),
            "a rate limit counts by `ip` or by `header:<name>`",
        ));
    }
    out
}

/// An HTTP header name: a token (RFC 9110), at most 128 characters.
fn header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// A control character (a header or path that would split a line).
fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// An IPv4 or IPv6 address, or one with a prefix length (`10.0.0.0/8`, `2001:db8::/32`).
fn valid_cidr(range: &str) -> bool {
    let (address, prefix) = match range.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (range, None),
    };
    let Ok(ip) = address.parse::<std::net::IpAddr>() else {
        return false;
    };
    let max = if ip.is_ipv4() { 32 } else { 128 };
    prefix.is_none_or(|p| p.parse::<u8>().is_ok_and(|n| n <= max))
}

/// Who may reach a route (spec H06 decision 4). Written `"none"`, `{ "basic": { "users_secret_ref":
/// … } }`, `{ "platform": { "roles": […] } }` or `"app"`; `"basic"` and `"platform"` alone still
/// read (and a gate without its data writes back that way, so a route's hash does not move).
#[derive(Debug, Clone, Default, PartialEq, Eq, ToSchema)]
pub enum RouteAuth {
    /// Anyone.
    #[default]
    None,
    /// HTTP basic credentials: the users are a secret of the resource's
    /// configuration holding htpasswd lines with bcrypt hashes (`name:$2y$…`), pinned with the
    /// release and read just in time when the edge is sent the route.
    Basic {
        /// The secret holding the users (a reference by name; the release pins it).
        users_secret_ref: Option<SecretRef>,
    },
    /// A signed-in member of the workspace with one of `roles` (any member when empty), through
    /// One's forward-auth (decision 4a).
    Platform {
        /// The roles let in.
        roles: Vec<String>,
    },
    /// A person signed in at the team's own OpenID Connect issuer (decision 4a), let
    /// in by a verified address on `allowed_emails` or a group on `allowed_groups`.
    Oidc(OidcGate),
    /// Whom the app gateway's policy lets in (spec 088 decision 21): the policy says who, and it
    /// changes without a release. A target without a gateway refuses the route.
    App,
}

/// A route's gate at a team's own OpenID Connect issuer (spec H06 decision 4a).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OidcGate {
    /// The issuer (`https://…`), as its discovery document names itself.
    pub issuer: String,
    /// The client registered at the issuer for this route.
    pub client_id: String,
    /// The variable of the route's process configuration holding the client's secret (none: a
    /// public client, PKCE only). One reads it at each sign-in, so a rotation applies at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// Verified addresses let in: `ada@example.com`, or `@example.com` for a whole domain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_emails: Vec<String>,
    /// Groups let in, as the ID token's `groups` claim names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_groups: Vec<String>,
}

impl RouteAuth {
    /// Anyone may pass.
    #[must_use]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

impl Serialize for RouteAuth {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::None => s.serialize_str("none"),
            Self::Basic {
                users_secret_ref: None,
            } => s.serialize_str("basic"),
            Self::Basic {
                users_secret_ref: Some(users),
            } => serde_json::json!({ "basic": { "users_secret_ref": users } }).serialize(s),
            Self::Platform { roles } if roles.is_empty() => s.serialize_str("platform"),
            Self::Platform { roles } => {
                serde_json::json!({ "platform": { "roles": roles } }).serialize(s)
            }
            Self::Oidc(gate) => serde_json::json!({ "oidc": gate }).serialize(s),
            Self::App => s.serialize_str("app"),
        }
    }
}

impl<'de> Deserialize<'de> for RouteAuth {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Basic {
            #[serde(default)]
            users_secret_ref: Option<SecretRef>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Platform {
            #[serde(default)]
            roles: Vec<String>,
        }
        const SHAPE: &str = "auth is `none`, `{ basic: { users_secret_ref } }`, `{ platform: { roles } }`, `{ oidc: { issuer, client_id, … } }` or `app`";
        let value = Value::deserialize(d)?;
        match value {
            Value::String(word) => match word.as_str() {
                "none" => Ok(Self::None),
                "basic" => Ok(Self::Basic {
                    users_secret_ref: None,
                }),
                "platform" => Ok(Self::Platform { roles: Vec::new() }),
                "app" => Ok(Self::App),
                _ => Err(<D::Error as serde::de::Error>::custom(SHAPE)),
            },
            Value::Object(map) if map.len() == 1 => {
                let (kind, inner) = map
                    .into_iter()
                    .next()
                    .ok_or_else(|| <D::Error as serde::de::Error>::custom(SHAPE))?;
                match kind.as_str() {
                    "basic" => {
                        let b: Basic = serde_json::from_value(inner)
                            .map_err(<D::Error as serde::de::Error>::custom)?;
                        Ok(Self::Basic {
                            users_secret_ref: b.users_secret_ref,
                        })
                    }
                    "oidc" => serde_json::from_value::<OidcGate>(inner)
                        .map(Self::Oidc)
                        .map_err(<D::Error as serde::de::Error>::custom),
                    "platform" => {
                        let p: Platform = serde_json::from_value(inner)
                            .map_err(<D::Error as serde::de::Error>::custom)?;
                        Ok(Self::Platform { roles: p.roles })
                    }
                    _ => Err(<D::Error as serde::de::Error>::custom(SHAPE)),
                }
            }
            _ => Err(<D::Error as serde::de::Error>::custom(SHAPE)),
        }
    }
}

/// The problems of one process's files and scaling policy.
fn process_problems(item: (usize, &Process)) -> Vec<WorkloadProblem> {
    let mut out = file_problems(item);
    out.extend(autoscale_problems(item));
    out
}

/// The problems of a process's scaling policy (spec 028 / H07 decision 18): 1 <= min <= max <=
/// [`Autoscale::MAX_REPLICAS`], and targets of 1 to 100 percent.
fn autoscale_problems((index, process): (usize, &Process)) -> Vec<WorkloadProblem> {
    let Some(policy) = &process.autoscale else {
        return Vec::new();
    };
    let pointer = format!("/processes/{index}/autoscale");
    let mut out = Vec::new();
    if policy.min == 0 || policy.min > policy.max || policy.max > Autoscale::MAX_REPLICAS {
        out.push(WorkloadProblem {
            pointer: pointer.clone(),
            message: format!(
                "autoscale keeps 1 <= min <= max <= {} replicas",
                Autoscale::MAX_REPLICAS
            ),
        });
    }
    let pct = |v: u32| (1..=100).contains(&v);
    if !pct(policy.cpu_target_pct) || policy.memory_target_pct.is_some_and(|m| !pct(m)) {
        out.push(WorkloadProblem {
            pointer,
            message: "an autoscale target is 1 to 100 percent".into(),
        });
    }
    out
}

/// The problems of a process's files (spec H09 decision 17): absolute paths, one file per path,
/// exactly one of content and a secret reference.
fn file_problems((index, process): (usize, &Process)) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    let mut push = |pointer: String, message: String| {
        out.push(WorkloadProblem { pointer, message });
    };
    let mut paths = std::collections::BTreeSet::new();
    for (f, file) in process.files.iter().enumerate() {
        let at = format!("/processes/{index}/files/{f}");
        if !file.mount_path.starts_with('/') {
            push(
                format!("{at}/mount_path"),
                "a file is mounted at an absolute path".to_owned(),
            );
        }
        if !paths.insert(file.mount_path.as_str()) {
            push(
                format!("{at}/mount_path"),
                format!("`{}` is mounted twice", file.mount_path),
            );
        }
        let sources = usize::from(file.content.is_some())
            + usize::from(file.secret_ref.is_some())
            + usize::from(file.certificate.is_some());
        if sources != 1 {
            push(
                at.clone(),
                format!(
                    "`{}` needs exactly one of content, secret_ref, certificate",
                    file.mount_path
                ),
            );
        }
        if let Some(c) = &file.certificate
            && (c.host.trim().is_empty() || c.host != c.host.to_ascii_lowercase())
        {
            push(
                at.clone(),
                format!(
                    "`{}`: a certificate names its host in lowercase",
                    file.mount_path
                ),
            );
        }
        if let Some(on) = file.certificate.as_ref().and_then(|c| c.on_renew.as_ref())
            && !on
                .signal
                .as_deref()
                .is_some_and(|s| OnRenew::SIGNALS.contains(&s))
        {
            push(
                at,
                format!(
                    "`{}`: on_renew sends one of the signals {}",
                    file.mount_path,
                    OnRenew::SIGNALS.join(", ")
                ),
            );
        }
    }
    out
}

/// The fields a volume of each kind may set (decision 1), by their wire names.
fn volume_fields_set(volume: &WorkloadVolume) -> Vec<&'static str> {
    let mut set = Vec::new();
    if volume.resource.is_some() {
        set.push("resource");
    }
    if volume.size_mib.is_some() {
        set.push("size_mib");
    }
    if volume.volume_id.is_some() {
        set.push("volume_id");
    }
    if volume.host_path.is_some() {
        set.push("host_path");
    }
    if volume.read_only {
        set.push("read_only");
    }
    if !volume.files.is_empty() {
        set.push("files");
    }
    if volume.medium.is_some() {
        set.push("medium");
    }
    if volume.class.is_some() {
        set.push("class");
    }
    if volume.access.is_some() {
        set.push("access");
    }
    if volume.per_replica {
        set.push("per_replica");
    }
    if volume.encryption.is_some() {
        set.push("encryption");
    }
    if volume.io_limits.is_some() {
        set.push("io_limits");
    }
    set
}

const fn volume_fields_allowed(kind: VolumeKind) -> &'static [&'static str] {
    match kind {
        VolumeKind::Named => &[
            "resource",
            "size_mib",
            "volume_id",
            "class",
            "access",
            "per_replica",
            "encryption",
            "io_limits",
        ],
        VolumeKind::Bind => &["host_path", "read_only"],
        VolumeKind::File => &["files"],
        VolumeKind::Tmpfs => &["size_mib", "medium"],
    }
}

/// The problems of the workload's volumes (spec 034 / H13 decisions 1, 12 and 14): names, the
/// fields each kind takes, bind host paths, and the files of file volumes.
fn volume_problems(volumes: &[WorkloadVolume]) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    let mut push = |pointer: String, message: String| {
        out.push(WorkloadProblem { pointer, message });
    };
    let mut names = std::collections::BTreeSet::new();
    for (v, volume) in volumes.iter().enumerate() {
        let at = format!("/volumes/{v}");
        if !valid_name(&volume.name) {
            push(
                format!("{at}/name"),
                format!("`{}` is not a name ([a-z][a-z0-9-]{{0,40}})", volume.name),
            );
        }
        if !names.insert(volume.name.as_str()) {
            push(
                format!("{at}/name"),
                format!("volume `{}` is listed twice", volume.name),
            );
        }
        let allowed = volume_fields_allowed(volume.kind);
        for field in volume_fields_set(volume) {
            if !allowed.contains(&field) {
                push(
                    format!("{at}/{field}"),
                    format!("a {} volume has no `{field}`", volume.kind.as_str()),
                );
            }
        }
        if volume.io_limits.is_some_and(|l| {
            [l.read_mbps, l.write_mbps, l.read_iops, l.write_iops].contains(&Some(0))
        }) {
            push(
                format!("{at}/io_limits"),
                "an IO limit is 1 or more (leave it out for none)".into(),
            );
        }
        if volume.size_mib == Some(0) {
            push(
                format!("{at}/size_mib"),
                "a volume's size is 1 MiB or more".into(),
            );
        }
        match volume.kind {
            VolumeKind::Bind => match &volume.host_path {
                None => push(
                    format!("{at}/host_path"),
                    "a bind volume names its host path".into(),
                ),
                Some(path) => {
                    if let Some(problem) = crate::mount_paths::bind_path_problem(path, &[]) {
                        push(format!("{at}/host_path"), problem);
                    }
                }
            },
            VolumeKind::File => {
                for (pointer, message) in file_item_problems(&volume.files) {
                    push(format!("{at}{pointer}"), message);
                }
            }
            VolumeKind::Named | VolumeKind::Tmpfs => {}
        }
    }
    out
}

/// The problems of a file volume's files: relative paths below the mount, one file per path,
/// exactly one source, the mode, and H09's size limits.
fn file_item_problems(files: &[FileItem]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if files.is_empty() {
        out.push((
            "/files".to_owned(),
            "a file volume holds one file or more".to_owned(),
        ));
    }
    let mut paths = std::collections::BTreeSet::new();
    let mut total = 0usize;
    for (f, item) in files.iter().enumerate() {
        let at = format!("/files/{f}");
        match crate::mount_paths::normalize_relative(&item.path) {
            Err(e) => out.push((format!("{at}/path"), format!("`{}` {e}", item.path))),
            Ok(normal) => {
                if !paths.insert(normal.clone()) {
                    out.push((format!("{at}/path"), format!("`{normal}` is listed twice")));
                }
            }
        }
        if item.content.is_some() == item.secret_ref.is_some() {
            out.push((
                at.clone(),
                format!("`{}` needs exactly one of content, secret_ref", item.path),
            ));
        }
        if item.mode.is_some_and(|m| m > 0o7777) {
            out.push((format!("{at}/mode"), "a mode is at most 0o7777".to_owned()));
        }
        let size = item.content.as_ref().map_or(0, String::len);
        if size > FILE_MAX_BYTES {
            out.push((
                format!("{at}/content"),
                format!("`{}` is larger than 1 MiB", item.path),
            ));
        }
        total = total.saturating_add(size);
    }
    if total > FILES_MAX_BYTES {
        out.push((
            "/files".to_owned(),
            "a file volume holds at most 16 MiB".to_owned(),
        ));
    }
    out
}

/// The problems of one process's mounts (decision 1): the volume exists, the path is allowed and
/// used once (with the process's files and tmpfs), a `sub_path` stays inside a named or bind
/// volume, the owner fields fit, and a memory tmpfs fits the memory limit.
fn mount_problems(
    index: usize,
    process: &Process,
    volumes: &[WorkloadVolume],
) -> Vec<WorkloadProblem> {
    let mut out = Vec::new();
    let mut push = |pointer: String, message: String| {
        out.push(WorkloadProblem { pointer, message });
    };
    let mut paths: std::collections::BTreeSet<String> = process
        .files
        .iter()
        .map(|f| f.mount_path.clone())
        .chain(
            process
                .runtime
                .iter()
                .flat_map(|r| r.tmpfs.iter().map(|t| t.path.clone())),
        )
        .filter_map(|p| crate::mount_paths::normalize_absolute(&p).ok())
        .collect();
    for (m, mount) in process.mounts.iter().enumerate() {
        let at = format!("/processes/{index}/mounts/{m}");
        let volume = volumes.iter().find(|v| v.name == mount.volume);
        if volume.is_none() {
            push(
                format!("{at}/volume"),
                format!("no volume `{}` in the workload", mount.volume),
            );
        }
        if let Some(problem) = crate::mount_paths::mount_path_problem(&mount.path) {
            push(format!("{at}/path"), problem);
        } else if let Ok(normal) = crate::mount_paths::normalize_absolute(&mount.path)
            && !paths.insert(normal.clone())
        {
            push(format!("{at}/path"), format!("`{normal}` is mounted twice"));
        }
        let kind = volume.map(|v| v.kind);
        if let Some(sub) = &mount.sub_path {
            if !matches!(kind, None | Some(VolumeKind::Named | VolumeKind::Bind)) {
                push(
                    format!("{at}/sub_path"),
                    "a sub_path selects a directory of a named or bind volume".into(),
                );
            } else if let Err(e) = crate::mount_paths::normalize_relative(sub) {
                push(
                    format!("{at}/sub_path"),
                    format!("the sub_path `{sub}` {e}"),
                );
            }
        }
        if kind == Some(VolumeKind::File)
            && (mount.uid.is_some() || mount.gid.is_some() || mount.mode.is_some())
        {
            push(
                at.clone(),
                "a file volume's files carry their own owner and mode".into(),
            );
        }
        if mount.mode.is_some_and(|m| m > 0o7777) {
            push(format!("{at}/mode"), "a mode is at most 0o7777".into());
        }
        if let Some(v) = volume
            && v.kind == VolumeKind::Tmpfs
            && v.medium.unwrap_or_default() == TmpfsMedium::Memory
            && process.resources.memory_mib > 0
            && v.tmpfs_size_mib() > process.resources.memory_mib
        {
            push(
                format!("{at}/volume"),
                format!(
                    "the memory tmpfs `{}` ({} MiB) is larger than the process's memory limit \
                     ({} MiB), which it counts against",
                    v.name,
                    v.tmpfs_size_mib(),
                    process.resources.memory_mib
                ),
            );
        }
    }
    out
}

/// One thing wrong with a workload: a JSON Pointer into it and a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkloadProblem {
    /// RFC 6901 pointer (`/processes/0/env/2`).
    pub pointer: String,
    /// What is wrong.
    pub message: String,
}

/// Whether `host` is a host name a node answers on: dot-separated labels of `[a-z0-9-]`, each of
/// 1 to 63 bytes, 253 at most in all.
#[must_use]
pub fn valid_host_name(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Whether `name` is a workload object name: `[a-z][a-z0-9-]{0,40}`, no trailing hyphen.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_lowercase())
        && bytes.len() <= 41
        && bytes.last() != Some(&b'-')
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Whether `digest` is `sha256:<64 lowercase hex>`.
#[must_use]
pub fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl Workload {
    /// An empty workload (no processes).
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            processes: Vec::new(),
            routes: Vec::new(),
            l4_routes: Vec::new(),
            volumes: Vec::new(),
            jobs: Vec::new(),
            depends_on: Vec::new(),
            render: None,
            cluster_objects: Vec::new(),
            app_network: None,
            app_host: None,
            internal_host: None,
        }
    }

    /// The canonical JSON text: keys sorted, no whitespace (decision 13).
    #[must_use]
    pub fn canonical_json(&self) -> String {
        // Serialising plain data cannot fail; an impossible failure hashes as `null`, which no
        // real workload ever equals.
        canonical_json(&serde_json::to_value(self).unwrap_or(Value::Null))
    }

    /// `sha256:<hex>` of [`Workload::canonical_json`]. Equal workloads have equal hashes and no
    /// two different ones do.
    #[must_use]
    pub fn hash(&self) -> String {
        sha256(&self.canonical_json())
    }

    /// The hash of each process alone (targets diff per process).
    #[must_use]
    pub fn process_hashes(&self) -> BTreeMap<String, String> {
        self.processes
            .iter()
            .map(|p| {
                let text = canonical_json(&serde_json::to_value(p).unwrap_or(Value::Null));
                (p.name.clone(), sha256(&text))
            })
            .collect()
    }

    /// Every structural problem: names, unique names, references between processes, ports,
    /// routes and volumes, digests, and one source per environment variable. Empty when valid.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one check after another, each with its pointer: splitting it hides none"
    )]
    pub fn problems(&self) -> Vec<WorkloadProblem> {
        let mut out = Vec::new();
        let mut push = |pointer: String, message: String| {
            out.push(WorkloadProblem { pointer, message });
        };
        // An app's name is a resource's name, which may end with a hyphen.
        if let Some(app) = self.app_network.as_deref()
            && !(app.len() <= 41 && valid_name(app.trim_end_matches('-')))
        {
            push(
                "/app_network".into(),
                format!("`{app}` is not the name of an app ([a-z][a-z0-9-]{{0,40}})"),
            );
        }
        if let Some(host) = self.app_host.as_deref() {
            if self.app_network.is_none() {
                push(
                    "/app_host".into(),
                    "a host on an app's network needs the app (`app_network`)".into(),
                );
            }
            if !valid_host_name(host) {
                push(
                    "/app_host".into(),
                    format!("`{host}` is not a host name (lower-case labels joined by dots)"),
                );
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for (i, p) in self.processes.iter().enumerate() {
            let at = format!("/processes/{i}");
            if !valid_name(&p.name) {
                push(
                    format!("{at}/name"),
                    format!("`{}` is not a name ([a-z][a-z0-9-]{{0,40}})", p.name),
                );
            }
            if !seen.insert(p.name.as_str()) {
                push(
                    format!("{at}/name"),
                    format!("`{}` is listed twice", p.name),
                );
            }
            for (d, dep) in p.depends_on.iter().enumerate() {
                if dep.process == p.name {
                    push(
                        format!("{at}/depends_on/{d}"),
                        "a process cannot wait for itself".into(),
                    );
                } else if !self.processes.iter().any(|q| q.name == dep.process) {
                    push(
                        format!("{at}/depends_on/{d}"),
                        format!("`{}` is not a process of this workload", dep.process),
                    );
                }
            }
            if p.singleton && (p.replicas > 1 || p.autoscale.is_some()) {
                push(
                    format!("{at}/singleton"),
                    "a singleton runs one replica at most (no `replicas` above 1, no `autoscale`)"
                        .into(),
                );
            }
            if !valid_digest(&p.image.digest) {
                push(
                    format!("{at}/image/digest"),
                    "an image is named by its digest (sha256:<64 hex>); tags are resolved at release time".into(),
                );
            }
            if p.image.registry.is_empty() || p.image.repository.is_empty() {
                push(
                    format!("{at}/image"),
                    "an image needs a registry and a repository".into(),
                );
            }
            for (e, var) in p.env.iter().enumerate() {
                let sources = usize::from(var.value.is_some())
                    + usize::from(var.secret_ref.is_some())
                    + usize::from(var.resource_ref.is_some());
                if sources != 1 {
                    push(
                        format!("{at}/env/{e}"),
                        format!(
                            "`{}` needs exactly one of value, secret_ref, resource_ref",
                            var.name
                        ),
                    );
                }
            }
            let mut ports = std::collections::BTreeSet::new();
            for (n, port) in p.ports.iter().enumerate() {
                if port.port == 0 {
                    push(format!("{at}/ports/{n}/port"), "a port is 1-65535".into());
                }
                if !ports.insert(port.name.as_str()) {
                    push(
                        format!("{at}/ports/{n}/name"),
                        format!("port `{}` is listed twice", port.name),
                    );
                }
            }
            if p.resources.gpu == Some(GpuRequest::Count(0)) {
                push(
                    format!("{at}/resources/gpu"),
                    "a GPU request is `all` or a count of 1 or more".into(),
                );
            }
            if let Some(runtime) = &p.runtime {
                for (pointer, message) in runtime.problems() {
                    push(format!("{at}/runtime{pointer}"), message);
                }
            }
            if let Some(metrics) = &p.metrics {
                for (pointer, message) in metrics.problems() {
                    push(format!("{at}/metrics{pointer}"), message);
                }
            }
        }
        if let Some(i) = dependency_cycle(&self.processes) {
            push(
                format!("/processes/{i}/depends_on"),
                "the processes' dependencies make a cycle".into(),
            );
        }
        for (r, route) in self.routes.iter().enumerate() {
            let at = format!("/routes/{r}");
            match self.processes.iter().find(|p| p.name == route.process) {
                None => push(
                    format!("{at}/process"),
                    format!("no process `{}`", route.process),
                ),
                Some(p) if p.reach.is_some() => push(
                    format!("{at}/process"),
                    format!("{}, so no route goes to it", app_alone(p)),
                ),
                Some(p) if !p.ports.iter().any(|port| port.name == route.port) => push(
                    format!("{at}/port"),
                    format!("process `{}` has no port `{}`", p.name, route.port),
                ),
                Some(_) => {}
            }
            if !route.path.starts_with('/') {
                push(format!("{at}/path"), "a route path starts with `/`".into());
            }
            for p in route_option_problems(&at, route) {
                push(p.pointer, p.message);
            }
        }
        for p in l4_route_problems(self) {
            push(p.pointer, p.message);
        }
        if self.jobs.len() > MAX_JOBS {
            push(
                "/jobs".into(),
                format!("at most {MAX_JOBS} jobs per workload"),
            );
        }
        for (j, job) in self.jobs.iter().enumerate() {
            let process = self.processes.iter().find(|p| p.name == job.process);
            if process.is_none() {
                push(
                    format!("/jobs/{j}/process"),
                    format!("no process `{}`", job.process),
                );
            }
            if self.jobs[..j].iter().any(|other| other.name == job.name) {
                push(
                    format!("/jobs/{j}/name"),
                    format!("another job is called `{}`", job.name),
                );
            }
            for (pointer, message) in job_problems(job, process) {
                push(format!("/jobs/{j}{pointer}"), message);
            }
        }
        out.extend(self.internal_host_problems());
        out.extend(self.processes.iter().enumerate().flat_map(process_problems));
        out.extend(volume_problems(&self.volumes));
        for (i, p) in self.processes.iter().enumerate() {
            out.extend(mount_problems(i, p, &self.volumes));
        }
        out
    }

    /// What is wrong with [`Workload::internal_host`]: a host that is no host name, or a process
    /// that is not one of the workload's with a port.
    fn internal_host_problems(&self) -> Vec<WorkloadProblem> {
        let Some(internal) = &self.internal_host else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if !valid_host_name(&internal.host) {
            out.push(WorkloadProblem {
                pointer: "/internal_host/host".into(),
                message: format!("`{}` is not a host name", internal.host),
            });
        }
        if !self
            .processes
            .iter()
            .any(|p| p.name == internal.process && !p.ports.is_empty())
        {
            out.push(WorkloadProblem {
                pointer: "/internal_host/process".into(),
                message: format!(
                    "`{}` is not a process of this workload with a port",
                    internal.process
                ),
            });
        }
        out
    }

    /// The workload's JSON Schema (2020-12 dialect, definitions under `$defs`), generated from
    /// these types.
    #[must_use]
    pub fn json_schema() -> Value {
        let mut defs = Vec::new();
        <Self as ToSchema>::schemas(&mut defs);
        let mut definitions = serde_json::Map::new();
        for (name, schema) in defs {
            definitions.insert(name, serde_json::to_value(schema).unwrap_or(Value::Null));
        }
        let mut root =
            serde_json::to_value(<Self as utoipa::PartialSchema>::schema()).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut root {
            map.insert(
                "$schema".into(),
                Value::from("https://json-schema.org/draft/2020-12/schema"),
            );
            map.insert("title".into(), Value::from("Ever One workload"));
            map.insert("$defs".into(), Value::Object(definitions));
        }
        let text = root
            .to_string()
            .replace("#/components/schemas/", "#/$defs/");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }
}

/// The canonical text of any JSON value: object keys sorted (by their UTF-8 bytes), no
/// whitespace, strings escaped as `serde_json` escapes them. Independent of whether a map in the
/// dependency tree preserves insertion order.
#[must_use]
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => out.push_str(&Value::String(s.clone()).to_string()),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                if let Some(v) = map.get(key) {
                    write_canonical(v, out);
                }
            }
            out.push('}');
        }
    }
}

/// `sha256:<hex>` of a text.
#[must_use]
pub fn sha256(text: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(text.as_bytes())))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{ERROR_PAGE_MAX, Workload, canonical_json, valid_digest, valid_name};

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

    fn sample() -> Workload {
        serde_json::from_value(json!({
            "processes": [{
                "name": "web",
                "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": DIGEST },
                "command": ["node"], "args": ["server.js"],
                "env": [
                    { "name": "MODE", "value": "production" },
                    { "name": "TOKEN", "secret_ref": { "name": "SHOP_TOKEN" } },
                    { "name": "DATABASE_URL", "resource_ref": { "resource": "db", "output": "url" } }
                ],
                "ports": [{ "name": "http", "port": 8080, "expose": "public" }],
                "probes": { "readiness": { "kind": "http", "port": "http", "path": "/healthz" } },
                "resources": { "cpu_millis": 500, "memory_mib": 512 },
                "replicas": 2,
                "restart": "on-failure",
                "mounts": [{ "volume": "data", "path": "/data" }],
                "user": "1000",
                "termination_grace_seconds": 20
            }, {
                "name": "worker",
                "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": DIGEST },
                "command": ["node", "worker.js"]
            }],
            "routes": [{ "name": "web", "hosts": ["shop.example.com"], "process": "web", "port": "http",
                         "sse": true, "body_limit": 1_048_576,
                         "auth": { "basic": { "users_secret_ref": { "name": "edge-users" } } } }],
            "volumes": [{ "name": "data", "size_mib": 1024 }],
            "jobs": [{ "name": "nightly", "process": "worker", "command": ["node", "nightly.js"], "schedule": "0 3 * * *" }],
            "depends_on": ["db"]
        }))
        .unwrap()
    }

    /// A workload with one process `web` (512 MiB) mounting what `mounts` says, beside `volumes`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the callers write the JSON inline"
    )]
    fn with_volumes(volumes: Value, mounts: Value) -> Workload {
        serde_json::from_value(json!({
            "processes": [{
                "name": "web",
                "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": DIGEST },
                "command": ["node"],
                "resources": { "memory_mib": 512 },
                "mounts": mounts
            }],
            "volumes": volumes
        }))
        .unwrap()
    }

    fn messages(workload: &Workload) -> Vec<String> {
        workload
            .problems()
            .into_iter()
            .map(|p| format!("{} {}", p.pointer, p.message))
            .collect()
    }

    /// Spec 089 / H68 decision 12: a workload's app network is named by its app, so it takes
    /// every resource name (`[a-z][a-z0-9-]{0,40}`, a trailing hyphen too) and nothing else.
    #[test]
    fn an_app_network_is_named_as_a_resource_is() {
        let with = |app: &str| {
            let mut workload = sample();
            workload.app_network = Some(app.to_owned());
            messages(&workload)
        };
        for good in ["shop", "shop-", "a", &format!("a{}", "-".repeat(40))] {
            assert!(with(good).is_empty(), "{good}: {:?}", with(good));
        }
        for bad in [
            "Shop",
            "-",
            "",
            "shop_db",
            "1shop",
            &format!("a{}", "-".repeat(41)),
        ] {
            assert!(
                with(bad).iter().any(|m| m.starts_with("/app_network ")),
                "{bad}: {:?}",
                with(bad)
            );
        }
    }

    /// Spec 089 / H68 decision 12: a host on an app's network is a host name, for a workload made
    /// for an app.
    #[test]
    fn an_app_host_is_a_host_name_on_an_apps_network() {
        let with = |app: Option<&str>, host: &str| {
            let mut workload = sample();
            workload.app_network = app.map(str::to_owned);
            workload.app_host = Some(host.to_owned());
            messages(&workload)
        };
        for good in ["shop-db.production.internal", "db", "a-1.b"] {
            assert!(
                with(Some("shop"), good).is_empty(),
                "{good}: {:?}",
                with(Some("shop"), good)
            );
        }
        for bad in ["", "Shop.internal", "a..b", ".a", "a_b.internal", "a b"] {
            assert!(
                with(Some("shop"), bad)
                    .iter()
                    .any(|m| m.starts_with("/app_host ")),
                "{bad}"
            );
        }
        assert!(
            with(None, "shop-db.production.internal")
                .iter()
                .any(|m| m.starts_with("/app_host ")),
            "no app, no host on its network"
        );
    }

    /// A volume written before H13 reads as a named one and serialises, and so hashes, exactly as
    /// before.
    #[test]
    fn a_volume_from_before_h13_is_named_and_unchanged() {
        let text = r#"{"name":"data","size_mib":1024}"#;
        let volume: super::WorkloadVolume = serde_json::from_str(text).unwrap();
        assert_eq!(volume.kind, super::VolumeKind::Named);
        assert_eq!(serde_json::to_string(&volume).unwrap(), text);
        assert_eq!(
            volume,
            super::WorkloadVolume::named("data", None, Some(1024))
        );
        let mount: super::Mount =
            serde_json::from_str(r#"{"volume":"data","path":"/data"}"#).unwrap();
        assert_eq!(mount, super::Mount::new("data", "/data"));
        assert_eq!(
            serde_json::to_string(&mount).unwrap(),
            r#"{"volume":"data","path":"/data"}"#
        );
    }

    #[test]
    fn each_kind_takes_only_its_own_fields() {
        let ok = with_volumes(
            json!([
                { "name": "data", "resource": "db-data", "size_mib": 1024, "volume_id": "res_1",
                  "class": "fast", "access": "exclusive", "per_replica": true, "encryption": "required",
                  "io_limits": { "read_mbps": 100, "write_iops": 500 } },
                { "name": "host", "kind": "bind", "host_path": "/srv/data", "read_only": true },
                { "name": "conf", "kind": "file", "files": [{ "path": "nginx.conf", "content": "x" }] },
                { "name": "scratch", "kind": "tmpfs", "medium": "disk", "size_mib": 128 }
            ]),
            json!([
                { "volume": "data", "path": "/data", "sub_path": "app", "uid": 1000, "gid": 1000, "mode": 448 },
                { "volume": "host", "path": "/host" },
                { "volume": "conf", "path": "/etc/nginx" },
                { "volume": "scratch", "path": "/scratch" }
            ]),
        );
        assert_eq!(messages(&ok), Vec::<String>::new());

        let bad = with_volumes(
            json!([
                { "name": "data", "host_path": "/srv" },
                { "name": "host", "kind": "bind", "host_path": "/srv", "size_mib": 1 },
                { "name": "conf", "kind": "file", "medium": "memory", "files": [{ "path": "a", "content": "x" }] },
                { "name": "scratch", "kind": "tmpfs", "resource": "x" },
                { "name": "limits", "io_limits": { "read_mbps": 0 } },
                { "name": "hostclass", "kind": "bind", "host_path": "/srv", "class": "fast" }
            ]),
            json!([]),
        );
        let got = messages(&bad);
        for want in [
            "/volumes/0/host_path a named volume has no `host_path`",
            "/volumes/1/size_mib a bind volume has no `size_mib`",
            "/volumes/2/medium a file volume has no `medium`",
            "/volumes/3/resource a tmpfs volume has no `resource`",
            "/volumes/4/io_limits an IO limit is 1 or more (leave it out for none)",
            "/volumes/5/class a bind volume has no `class`",
        ] {
            assert!(got.iter().any(|m| m == want), "{want} in {got:#?}");
        }
    }

    #[test]
    fn volume_names_are_names_and_unique() {
        let bad = with_volumes(
            json!([{ "name": "Data" }, { "name": "x" }, { "name": "x" }, { "name": "z", "size_mib": 0 }]),
            json!([]),
        );
        let got = messages(&bad);
        assert!(
            got.iter().any(|m| m.starts_with("/volumes/0/name")),
            "{got:#?}"
        );
        assert!(
            got.iter()
                .any(|m| m == "/volumes/2/name volume `x` is listed twice"),
            "{got:#?}"
        );
        assert!(
            got.iter().any(|m| m.starts_with("/volumes/3/size_mib")),
            "{got:#?}"
        );
    }

    /// A-H13-8 (contract half): a bind volume names a host path outside the deny list.
    #[test]
    fn bind_volumes_name_an_allowed_host_path() {
        for (path, refused) in [
            ("/etc", true),
            ("/var/lib/docker/volumes", true),
            ("/srv/../etc/shadow", true),
            ("relative", true),
            ("/srv/data", false),
        ] {
            let w = with_volumes(
                json!([{ "name": "host", "kind": "bind", "host_path": path }]),
                json!([{ "volume": "host", "path": "/host" }]),
            );
            assert_eq!(
                !messages(&w).is_empty(),
                refused,
                "{path}: {:?}",
                messages(&w)
            );
        }
        let missing = with_volumes(json!([{ "name": "host", "kind": "bind" }]), json!([]));
        assert_eq!(
            messages(&missing),
            vec!["/volumes/0/host_path a bind volume names its host path"]
        );
    }

    #[test]
    fn file_volumes_hold_bounded_files_below_their_mount() {
        let big = "x".repeat(super::FILE_MAX_BYTES + 1);
        let w = with_volumes(
            json!([
                { "name": "empty", "kind": "file" },
                { "name": "conf", "kind": "file", "files": [
                    { "path": "/abs", "content": "x" },
                    { "path": "a/../../b", "content": "x" },
                    { "path": "dup", "content": "x" },
                    { "path": "./dup", "content": "x" },
                    { "path": "both", "content": "x", "secret_ref": { "name": "S" } },
                    { "path": "neither" },
                    { "path": "mode", "content": "x", "mode": 0o10000 },
                    { "path": "big", "content": big }
                ]}
            ]),
            json!([]),
        );
        let got = messages(&w);
        for want in [
            "/volumes/0/files a file volume holds one file or more",
            "/volumes/1/files/0/path `/abs` is not a relative path",
            "/volumes/1/files/1/path `a/../../b` has a `..` step",
            "/volumes/1/files/3/path `dup` is listed twice",
            "/volumes/1/files/4 `both` needs exactly one of content, secret_ref",
            "/volumes/1/files/5 `neither` needs exactly one of content, secret_ref",
            "/volumes/1/files/6/mode a mode is at most 0o7777",
            "/volumes/1/files/7/content `big` is larger than 1 MiB",
        ] {
            assert!(got.iter().any(|m| m == want), "{want} in {got:#?}");
        }
        // The total is bounded too.
        let files: Vec<Value> = (0..17)
            .map(|i| json!({ "path": format!("f{i}"), "content": "x".repeat(super::FILE_MAX_BYTES) }))
            .collect();
        let w = with_volumes(
            json!([{ "name": "conf", "kind": "file", "files": files }]),
            json!([]),
        );
        assert_eq!(
            messages(&w),
            vec!["/volumes/0/files a file volume holds at most 16 MiB"]
        );
    }

    #[test]
    fn mounts_use_allowed_paths_once() {
        let w: Workload = serde_json::from_value(json!({
            "processes": [{
                "name": "web",
                "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": DIGEST },
                "command": ["node"],
                "resources": { "memory_mib": 512 },
                "files": [{ "mount_path": "/etc/app.conf", "mode": 292, "content": "x" }],
                "runtime": { "tmpfs": [{ "path": "/scratch", "size_mib": 8 }] },
                "mounts": [
                    { "volume": "data", "path": "relative" },
                    { "volume": "data", "path": "/proc/self" },
                    { "volume": "data", "path": "/" },
                    { "volume": "data", "path": "/data" },
                    { "volume": "data", "path": "/data/" },
                    { "volume": "data", "path": "/etc/app.conf" },
                    { "volume": "data", "path": "/scratch" },
                    { "volume": "ghost", "path": "/ghost" },
                    { "volume": "data", "path": "/sub", "sub_path": "../x" },
                    { "volume": "data", "path": "/mode", "mode": 0o10000 },
                    { "volume": "data", "path": "/dev/shm" }
                ]
            }],
            "volumes": [{ "name": "data" }]
        }))
        .unwrap();
        let got = messages(&w);
        for want in [
            "/processes/0/mounts/0/path the mount path `relative` is not an absolute path",
            "/processes/0/mounts/1/path nothing is mounted over `/proc/self`",
            "/processes/0/mounts/2/path nothing is mounted over `/`",
            "/processes/0/mounts/4/path `/data` is mounted twice",
            "/processes/0/mounts/5/path `/etc/app.conf` is mounted twice",
            "/processes/0/mounts/6/path `/scratch` is mounted twice",
            "/processes/0/mounts/7/volume no volume `ghost` in the workload",
            "/processes/0/mounts/8/sub_path the sub_path `../x` has a `..` step",
            "/processes/0/mounts/9/mode a mode is at most 0o7777",
        ] {
            assert!(got.iter().any(|m| m == want), "{want} in {got:#?}");
        }
        // Control: `/data` once and `/dev/shm` are fine.
        assert!(
            !got.iter().any(|m| m.starts_with("/processes/0/mounts/3")),
            "{got:#?}"
        );
        assert!(
            !got.iter().any(|m| m.starts_with("/processes/0/mounts/10")),
            "{got:#?}"
        );
    }

    #[test]
    fn mount_options_fit_the_volume_kind() {
        let w = with_volumes(
            json!([
                { "name": "conf", "kind": "file", "files": [{ "path": "a", "content": "x" }] },
                { "name": "ram", "kind": "tmpfs", "size_mib": 1024 },
                { "name": "small", "kind": "tmpfs" },
                { "name": "disk", "kind": "tmpfs", "medium": "disk", "size_mib": 4096 }
            ]),
            json!([
                { "volume": "conf", "path": "/conf", "sub_path": "a" },
                { "volume": "conf", "path": "/conf2", "uid": 1 },
                { "volume": "ram", "path": "/ram" },
                { "volume": "small", "path": "/small" },
                { "volume": "disk", "path": "/disk" }
            ]),
        );
        let got = messages(&w);
        assert!(
            got.contains(&"/processes/0/mounts/0/sub_path a sub_path selects a directory of a named or bind volume".to_owned()),
            "{got:#?}"
        );
        assert!(
            got.contains(
                &"/processes/0/mounts/1 a file volume's files carry their own owner and mode"
                    .to_owned()
            ),
            "{got:#?}"
        );
        assert!(
            got.iter()
                .any(|m| m
                    .starts_with("/processes/0/mounts/2/volume the memory tmpfs `ram` (1024 MiB)")),
            "{got:#?}"
        );
        // Control: 64 MiB in memory fits 512 MiB; a disk tmpfs does not count against memory.
        assert_eq!(got.len(), 3, "{got:#?}");
    }

    #[test]
    fn canonical_text_sorts_keys_and_drops_whitespace() {
        let a = json!({ "b": 1, "a": { "y": [1, 2], "x": "é\"" } });
        assert_eq!(canonical_json(&a), r#"{"a":{"x":"é\"","y":[1,2]},"b":1}"#);
    }

    /// A-H01-6, stability: the hash is a function of the content, never of key order or
    /// whitespace in the text it was read from.
    #[test]
    fn the_hash_ignores_key_order_and_whitespace() {
        let workload = sample();
        let text = serde_json::to_string(&workload).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        for seed in 0..64_u64 {
            let shuffled = shuffle(&value, seed);
            let spaced = if seed % 2 == 0 {
                serde_json::to_string_pretty(&shuffled).unwrap()
            } else {
                serde_json::to_string(&shuffled)
                    .unwrap()
                    .replace(',', " ,\n\t")
            };
            let reread: Workload = serde_json::from_str(&spaced).unwrap();
            assert_eq!(reread.hash(), workload.hash(), "seed {seed}");
        }
    }

    /// Rebuilds `value` with every object's keys in a seed-dependent order.
    fn shuffle(value: &Value, seed: u64) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by_key(|(k, _)| {
                    let mut h = seed ^ 0x9e37_79b9_7f4a_7c15;
                    for b in k.bytes() {
                        h = h.wrapping_mul(0x0100_0000_01b3) ^ u64::from(b);
                    }
                    h
                });
                // `serde_json::Map` may sort on insert; the text is what carries the order, so
                // build it by hand.
                let text = format!(
                    "{{{}}}",
                    entries
                        .iter()
                        .map(|(k, v)| format!(
                            "{}:{}",
                            Value::String((*k).clone()),
                            serde_json::to_string(&shuffle(v, seed)).unwrap()
                        ))
                        .collect::<Vec<_>>()
                        .join(",")
                );
                serde_json::from_str(&text).unwrap()
            }
            Value::Array(items) => Value::Array(items.iter().map(|v| shuffle(v, seed)).collect()),
            other => other.clone(),
        }
    }

    /// Every leaf of `value` with its pointer.
    fn leaves(value: &Value, at: &str, out: &mut Vec<(String, Value)>) {
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    leaves(v, &format!("{at}/{k}"), out);
                }
            }
            Value::Array(items) => {
                for (i, v) in items.iter().enumerate() {
                    leaves(v, &format!("{at}/{i}"), out);
                }
            }
            leaf => out.push((at.to_owned(), leaf.clone())),
        }
    }

    /// A different leaf of the same type.
    fn mutate(leaf: &Value) -> Value {
        match leaf {
            Value::String(s) => Value::String(format!("{s}x")),
            Value::Number(n) => json!(n.as_u64().unwrap_or(0) + 1),
            Value::Bool(b) => Value::Bool(!b),
            Value::Null => json!(1),
            other => other.clone(),
        }
    }

    /// A-H01-6, sensitivity: changing any one field changes the hash (a mutation per leaf of a
    /// workload that sets every field).
    #[test]
    fn the_hash_changes_with_every_field() {
        let workload = sample();
        let value = serde_json::to_value(&workload).unwrap();
        let mut all = Vec::new();
        leaves(&value, "", &mut all);
        assert!(all.len() > 40, "the sample sets every field: {}", all.len());
        let base = workload.hash();
        let mut changed = 0;
        for (pointer, leaf) in &all {
            let mut copy = value.clone();
            *copy.pointer_mut(pointer).unwrap() = mutate(leaf);
            let Ok(mutated) = serde_json::from_value::<Workload>(copy) else {
                // An enum given a value it does not have: not a workload at all.
                continue;
            };
            assert_ne!(mutated.hash(), base, "{pointer} did not change the hash");
            changed += 1;
        }
        assert!(changed > 30, "{changed} mutations were workloads");
        // Known-good control: re-serialising unchanged keeps the hash.
        let same: Workload = serde_json::from_value(value).unwrap();
        assert_eq!(same.hash(), base);
    }

    /// A-H01-14: the golden workloads hash as they did when recorded (before any field of spec
    /// §3.8 existed). A later spec that adds a field and breaks one of these broke the rule that
    /// new fields are skipped when absent.
    #[test]
    fn golden_hashes_are_unchanged() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/workloads");
        let golden: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("hashes.json")).expect("the golden hashes"),
        )
        .unwrap();
        let golden = golden.as_object().unwrap();
        assert!(golden.len() >= 3, "{golden:?}");
        for (file, want) in golden {
            let workload: Workload = serde_json::from_str(
                &std::fs::read_to_string(dir.join(file)).expect("a golden workload"),
            )
            .unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(workload.hash(), want.as_str().unwrap(), "{file}");
        }
    }

    /// The control for the rule above: an optional field that is present does change the text.
    #[test]
    fn an_absent_optional_field_is_not_in_the_text() {
        let mut workload = sample();
        let text = workload.canonical_json();
        assert!(!text.contains("render"));
        workload.render = Some(super::RenderRef {
            render_id: "r1".into(),
            target: "fake".into(),
        });
        assert!(workload.canonical_json().contains(r#""render":{"#));
        assert_ne!(workload.canonical_json(), text);
    }

    #[test]
    fn problems_name_what_is_wrong() {
        assert!(sample().problems().is_empty(), "{:?}", sample().problems());
        let mut bad = sample();
        bad.processes[0].image.digest = "latest".into();
        bad.processes[0].env[0].secret_ref = Some(super::SecretRef::named("X"));
        bad.routes[0].port = "nope".into();
        bad.processes[1].name = "web".into();
        bad.jobs[0].process = "ghost".into();
        bad.processes[0].singleton = true;
        bad.processes[0].replicas = 2;
        bad.processes[0].depends_on = vec![super::ProcessDependency {
            process: "ghost".into(),
            condition: super::StartCondition::Healthy,
        }];
        let problems: Vec<String> = bad
            .problems()
            .iter()
            .map(|p| format!("{} {}", p.pointer, p.message))
            .collect();
        for want in [
            "/processes/0/image/digest",
            "/processes/0/env/0",
            "/routes/0/port",
            "/processes/1/name",
            "/jobs/0/process",
            "/processes/0/singleton",
            "/processes/0/depends_on/0",
        ] {
            assert!(
                problems.iter().any(|p| p.starts_with(want)),
                "{want} in {problems:#?}"
            );
        }
    }

    /// Spec 037 / H16 decision 16: an app's metrics endpoint is checked, takes `/metrics` when
    /// no path is given, and is absent from the text (and the hash) when unset.
    #[test]
    fn a_metrics_endpoint_is_checked_and_optional() {
        let mut w = sample();
        let text = w.canonical_json();
        assert!(!text.contains("metrics"));
        w.processes[0].metrics = Some(serde_json::from_value(json!({ "port": 9100 })).unwrap());
        assert_eq!(w.processes[0].metrics.as_ref().unwrap().path, "/metrics");
        assert!(w.problems().is_empty(), "{:?}", w.problems());
        assert_ne!(w.canonical_json(), text);
        w.processes[0].metrics = Some(super::AppMetrics {
            port: 0,
            path: "metrics here".into(),
        });
        let problems: Vec<String> = w.problems().into_iter().map(|p| p.pointer).collect();
        assert_eq!(
            problems,
            ["/processes/0/metrics/port", "/processes/0/metrics/path"]
        );
        assert!(
            serde_json::from_value::<super::AppMetrics>(json!({ "port": 1, "every": 5 })).is_err(),
            "unknown fields are refused"
        );
    }

    /// A route's `access_log` is `sampled` unless set, and absent from the text (and the hash)
    /// then (spec 037 / H16 decision 21).
    #[test]
    fn a_route_access_log_is_sampled_unless_set() {
        let route: super::Route =
            serde_json::from_value(json!({ "name": "http", "process": "web", "port": "http" }))
                .unwrap();
        assert_eq!(route.access_log, super::RouteAccessLog::Sampled);
        assert!(
            !serde_json::to_string(&route)
                .unwrap()
                .contains("access_log")
        );
        let off: super::Route = serde_json::from_value(
            json!({ "name": "http", "process": "web", "port": "http", "access_log": "off" }),
        )
        .unwrap();
        assert_eq!(off.access_log, super::RouteAccessLog::Off);
        assert!(
            serde_json::to_string(&off)
                .unwrap()
                .contains(r#""access_log":"off""#)
        );
        assert!(
            serde_json::from_value::<super::Route>(
                json!({ "name": "http", "process": "web", "port": "http", "access_log": "some" })
            )
            .is_err()
        );
    }

    #[test]
    fn names_and_digests() {
        assert!(valid_name("web") && valid_name("a1-b"));
        assert!(!valid_name("Web") && !valid_name("1a") && !valid_name("a-") && !valid_name(""));
        assert!(valid_digest(DIGEST));
        assert!(!valid_digest("sha256:ABC") && !valid_digest("latest"));
    }

    /// Spec H06 decision 4: a route's options are checked where they are written, and a route
    /// without them serializes as before (its hash does not move).
    #[test]
    fn route_options_are_checked_and_absent_ones_leave_the_route_as_it_was() {
        let plain = sample();
        let before = serde_json::to_value(&plain.routes[0]).unwrap();
        for absent in [
            "strip_prefix",
            "add_prefix",
            "protocol",
            "websocket",
            "timeouts",
            "compression",
            "headers",
            "redirects",
            "ip_allow",
            "rate_limit",
            "error_pages",
        ] {
            assert!(before.get(absent).is_none(), "{absent} in {before}");
        }
        let mut good = sample();
        good.routes[0] = serde_json::from_value(json!({
            "name": "web", "process": "web", "port": "http",
            "strip_prefix": true, "add_prefix": "/v2", "protocol": "grpc", "websocket": false,
            "timeouts": { "read": 30 }, "compression": false,
            "headers": { "request_set": { "X-Env": "prod" }, "response_remove": ["Server"] },
            "redirects": [{ "from_path": "/old", "to": "https://example.com/new" }],
            "ip_allow": ["10.0.0.0/8", "2001:db8::/32", "192.0.2.7"],
            "rate_limit": { "requests_per_minute": 600, "burst": 50, "key": "header:X-Api-Key" },
            "error_pages": { "502": "<p>Back soon</p>", "504": "<p>Slow</p>" },
        }))
        .unwrap();
        assert!(good.problems().is_empty(), "{:?}", good.problems());
        assert_eq!(good.routes[0].error_pages[&502], "<p>Back soon</p>");
        assert_eq!(
            good.routes[0].redirects[0].status, 308,
            "permanent by default"
        );

        let mut bad = sample();
        bad.routes[0] = serde_json::from_value(json!({
            "name": "web", "process": "web", "port": "http",
            "add_prefix": "v2", "timeouts": { "idle": 0 },
            "headers": { "response_set": { "Bad Name": "x", "X-Split": "a\r\nSet-Cookie: y" } },
            "redirects": [
                { "from_path": "old", "to": "javascript:alert(1)", "status": 200 },
                { "from_path": "old", "to": "/new" },
            ],
            "ip_allow": ["10.0.0.0/33", "example.com"],
            "rate_limit": { "requests_per_minute": 0, "key": "cookie" },
            "error_pages": { "404": "<p>gone</p>", "502": " ", "503": "x".repeat(ERROR_PAGE_MAX + 1) },
        }))
        .unwrap();
        let problems: Vec<String> = bad.problems().iter().map(|p| p.pointer.clone()).collect();
        for want in [
            "/routes/0/add_prefix",
            "/routes/0/timeouts/idle",
            "/routes/0/headers/response_set/Bad Name",
            "/routes/0/headers/response_set/X-Split",
            "/routes/0/redirects/0/from_path",
            "/routes/0/redirects/0/to",
            "/routes/0/redirects/0/status",
            "/routes/0/redirects/1/from_path",
            "/routes/0/ip_allow/0",
            "/routes/0/ip_allow/1",
            "/routes/0/rate_limit/requests_per_minute",
            "/routes/0/rate_limit/key",
            "/routes/0/error_pages/404",
            "/routes/0/error_pages/502",
            "/routes/0/error_pages/503",
        ] {
            assert!(
                problems.iter().any(|p| p == want),
                "{want} in {problems:#?}"
            );
        }
    }

    /// A route's gate reads in its old words and in its new shapes; without data it writes back as
    /// the word (a route's hash does not move); a basic gate names its users.
    #[test]
    fn route_gates_read_old_and_new_and_write_back_the_same() {
        use super::RouteAuth;
        for word in ["none", "basic", "platform", "app"] {
            let auth: RouteAuth = serde_json::from_value(json!(word)).unwrap();
            assert_eq!(serde_json::to_value(&auth).unwrap(), json!(word));
        }
        let basic = json!({ "basic": { "users_secret_ref": { "name": "edge-users" } } });
        let auth: RouteAuth = serde_json::from_value(basic.clone()).unwrap();
        assert!(matches!(
            &auth,
            RouteAuth::Basic { users_secret_ref: Some(r) } if r.name == "edge-users"
        ));
        assert_eq!(serde_json::to_value(&auth).unwrap(), basic);
        let platform = json!({ "platform": { "roles": ["admin"] } });
        let auth: RouteAuth = serde_json::from_value(platform.clone()).unwrap();
        assert_eq!(serde_json::to_value(&auth).unwrap(), platform);
        for bad in [
            json!("oauth"),
            json!({ "basic": { "users": [] } }),
            json!({ "basic": {}, "platform": {} }),
            json!(3),
        ] {
            assert!(
                serde_json::from_value::<RouteAuth>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        let mut gated = sample();
        gated.routes[0].auth = RouteAuth::Basic {
            users_secret_ref: None,
        };
        gated.routes[0].public_paths = vec!["/healthz".into(), "hooks".into()];
        let problems: Vec<String> = gated.problems().iter().map(|p| p.pointer.clone()).collect();
        for want in [
            "/routes/0/auth/basic/users_secret_ref",
            "/routes/0/public_paths/1",
        ] {
            assert!(
                problems.iter().any(|p| p == want),
                "{want} in {problems:#?}"
            );
        }
    }

    /// Who may open an app is the gateway's policy's to say (spec 088 decision 21): the route carries
    /// no list of its own, and one beside it is refused instead of read by nobody.
    #[test]
    fn an_app_gate_leaves_everything_to_the_policy() {
        use super::RouteAuth;
        let mut gated = sample();
        gated.routes[0].auth = RouteAuth::App;
        gated.routes[0].public_paths.clear();
        assert!(gated.problems().is_empty(), "{:#?}", gated.problems());
        gated.routes[0].public_paths = vec!["/hooks".into()];
        let problems = gated.problems();
        assert_eq!(problems.len(), 1, "{problems:#?}");
        assert_eq!(problems[0].pointer, "/routes/0/public_paths");
        for bad in [json!({ "app": {} }), json!({ "app": { "roles": [] } })] {
            assert!(
                serde_json::from_value::<RouteAuth>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    /// An `oidc` gate reads and writes back its shape; it names an http(s) issuer (the sign-in's
    /// own checks refuse private ones), a one-line client, a variable for its secret, and lets in
    /// someone.
    #[test]
    fn an_oidc_gate_reads_back_and_names_its_issuer_client_and_who_passes() {
        use super::RouteAuth;
        let oidc = json!({ "oidc": {
            "issuer": "https://id.example.com", "client_id": "app",
            "client_secret": "GATE_SECRET", "allowed_emails": ["@example.com"],
        } });
        let auth: RouteAuth = serde_json::from_value(oidc.clone()).unwrap();
        assert!(
            matches!(&auth, RouteAuth::Oidc(g) if g.client_secret.as_deref() == Some("GATE_SECRET")),
            "{auth:?}"
        );
        assert_eq!(serde_json::to_value(&auth).unwrap(), oidc);
        let mut gated = sample();
        gated.routes[0].auth = auth;
        assert!(gated.problems().is_empty(), "{:#?}", gated.problems());
        for bad in [
            json!({ "oidc": { "client_id": "app", "allowed_groups": ["ops"] } }),
            json!({ "oidc": { "issuer": "https://id.example.com", "client_id": "app", "extra": 1 } }),
        ] {
            assert!(
                serde_json::from_value::<RouteAuth>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        let wrong: RouteAuth = serde_json::from_value(json!({ "oidc": {
            "issuer": "ftp://id.example.com", "client_id": "", "client_secret": "not a name",
            "allowed_emails": ["nobody"],
        } }))
        .unwrap();
        gated.routes[0].auth = wrong;
        let problems: Vec<String> = gated.problems().iter().map(|p| p.pointer.clone()).collect();
        for want in ["issuer", "client_id", "client_secret", "allowed_emails/0"] {
            let want = format!("/routes/0/auth/oidc/{want}");
            assert!(problems.contains(&want), "{want} in {problems:#?}");
        }
        let nobody: RouteAuth = serde_json::from_value(
            json!({ "oidc": { "issuer": "https://id.example.com", "client_id": "app" } }),
        )
        .unwrap();
        gated.routes[0].auth = nobody;
        assert!(!gated.problems().is_empty(), "an oidc gate lets in someone");
    }

    #[test]
    fn unknown_fields_are_refused() {
        let err = serde_json::from_value::<Workload>(json!({ "processes": [], "extra": 1 }));
        assert!(err.is_err());
    }

    #[test]
    fn the_json_schema_names_every_type() {
        let schema = Workload::json_schema();
        let defs = schema["$defs"].as_object().unwrap();
        for name in [
            "Process", "ImageRef", "EnvVar", "Port", "Probe", "Route", "Mount", "Job",
        ] {
            assert!(defs.contains_key(name), "{name} in {:?}", defs.keys());
        }
        assert!(!schema.to_string().contains("#/components/"));
        assert_eq!(schema["properties"]["processes"]["type"], "array");
    }
}

#[cfg(test)]
mod job_tests {
    #![allow(
        clippy::unwrap_used,
        reason = "a test: a failed assertion is the failure"
    )]

    use serde_json::{Value, json};

    use super::{Job, JobBackoff, JobConcurrency, JobInterpreter, Workload};

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

    #[expect(
        clippy::needless_pass_by_value,
        reason = "a test builds each workload from a value it hands over"
    )]
    fn with_jobs(jobs: Value) -> Workload {
        serde_json::from_value(json!({
            "processes": [{
                "name": "web",
                "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": DIGEST },
                "mounts": [{ "volume": "data", "path": "/data" }]
            }],
            "volumes": [{ "name": "data", "size_mib": 64 }],
            "jobs": jobs
        }))
        .unwrap()
    }

    fn messages(workload: &Workload) -> Vec<String> {
        workload
            .problems()
            .into_iter()
            .map(|p| format!("{} {}", p.pointer, p.message))
            .collect()
    }

    /// Spec 040 decision 16: a job inside a replica has the replica's limits, mounts and
    /// secrets, so it names none of its own; the same job in a container may (control).
    #[test]
    fn a_job_inside_a_replica_takes_no_limits_mounts_or_secrets_of_its_own() {
        let plain = with_jobs(json!([{ "name": "flush", "process": "web",
                                       "command": ["bin/flush"], "mode": "exec",
                                       "env_overrides": [{ "name": "LEVEL", "value": "2" }] }]));
        assert!(messages(&plain).is_empty(), "{:?}", messages(&plain));
        let own = with_jobs(json!([{ "name": "flush", "process": "web",
                                     "command": ["bin/flush"], "mode": "exec",
                                     "resources": { "cpu_millis": 100, "memory_mib": 64 },
                                     "mounts": ["data"],
                                     "env_overrides": [{ "name": "KEY",
                                                         "secret_ref": { "name": "k" } }] }]));
        let got = messages(&own);
        for pointer in [
            "/jobs/0/resources",
            "/jobs/0/mounts",
            "/jobs/0/env_overrides",
        ] {
            assert!(
                got.iter().any(|m| m.starts_with(pointer)),
                "{pointer} in {got:?}"
            );
        }
        let container = with_jobs(json!([{ "name": "flush", "process": "web",
                                           "command": ["bin/flush"],
                                           "resources": { "cpu_millis": 100, "memory_mib": 64 },
                                           "mounts": ["data"] }]));
        assert!(
            messages(&container).is_empty(),
            "{:?}",
            messages(&container)
        );
    }

    #[test]
    fn a_job_written_before_the_new_fields_reads_and_writes_as_it_did() {
        let old = json!({ "name": "nightly", "process": "web", "command": ["bin/report"], "schedule": "0 2 * * *" });
        let job: Job = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(job.concurrency, JobConcurrency::Forbid);
        assert_eq!(
            (job.starting_deadline_s, job.active_deadline_s),
            (300, 3_600)
        );
        assert_eq!((job.retries, job.backoff), (0, JobBackoff::default()));
        assert_eq!((job.keep.runs, job.keep.days), (100, 30));
        // Serialised as before, so a release's hash does not move.
        assert_eq!(serde_json::to_value(&job).unwrap(), old);
        assert!(messages(&with_jobs(json!([old]))).is_empty());
    }

    #[test]
    fn a_job_with_every_field_round_trips() {
        let full = json!({
            "name": "report", "process": "web",
            "shell": { "interpreter": "bash", "script": "bin/report --yesterday" },
            "args": ["--fast"],
            "env_overrides": [{ "name": "MODE", "value": "batch" }],
            "mounts": ["data"],
            "schedule": "0 2 * * *", "timezone": "Europe/Berlin",
            "concurrency": "replace", "starting_deadline_s": 60, "active_deadline_s": 900,
            "retries": 2, "backoff": { "base_s": 5, "max_s": 60 },
            "resources": { "cpu_millis": 250, "memory_mib": 256 },
            "mode": "exec", "keep": { "runs": 10, "days": 7 },
            "max_consecutive_failures": 3, "notify_on_success": true
        });
        let job: Job = serde_json::from_value(full.clone()).unwrap();
        assert_eq!(serde_json::to_value(&job).unwrap(), full);
        assert_eq!(
            job.shell.as_ref().map(|s| s.interpreter),
            Some(JobInterpreter::Bash)
        );
        assert_eq!(
            job.argv(),
            ["bash", "-c", "bin/report --yesterday", "--fast"]
        );
        // Every field reads and writes back; as a container job it is right (one inside a replica
        // takes no limits or mounts of its own, spec 040 / H19).
        let mut container = full;
        container.as_object_mut().unwrap().remove("mode");
        assert!(messages(&with_jobs(json!([container]))).is_empty());
    }

    #[test]
    fn what_is_wrong_with_a_job_is_named_at_its_field() {
        let got = messages(&with_jobs(json!([
            { "name": "Bad_Name", "process": "web", "command": ["x"] },
            { "name": "both", "process": "web", "command": ["x"], "shell": { "script": "y" } },
            { "name": "neither", "process": "web" },
            { "name": "long", "process": "web", "shell": { "script": "x".repeat(16 * 1024 + 1) } },
            { "name": "late", "process": "web", "command": ["x"], "active_deadline_s": 86_401 },
            { "name": "eager", "process": "web", "command": ["x"], "retries": 11 },
            { "name": "mounts", "process": "web", "command": ["x"], "mounts": ["nope"] },
            { "name": "zone", "process": "web", "command": ["x"], "timezone": "UTC" },
            { "name": "ghost", "process": "nobody", "command": ["x"] },
            { "name": "back", "process": "web", "command": ["x"], "backoff": { "base_s": 10, "max_s": 5 } },
            { "name": "both", "process": "web", "command": ["x"] }
        ])));
        for want in [
            "/jobs/0/name a job name is a lower-case letter, then up to 40 lower-case letters, digits or `-`",
            "/jobs/1/command give `command` or `shell`, not both",
            "/jobs/2/command give `command` or `shell`",
            "/jobs/3/shell/script a script is at most 16 KiB",
            "/jobs/4/active_deadline_s between 1 and 86400 seconds",
            "/jobs/5/retries at most 10",
            "/jobs/6/mounts/0 process `web` mounts no volume `nope`",
            "/jobs/7/timezone a time zone without a schedule",
            "/jobs/8/process no process `nobody`",
            "/jobs/9/backoff `base_s` is at least 1 and `max_s` at least `base_s`",
            "/jobs/10/name another job is called `both`",
        ] {
            assert!(got.iter().any(|m| m == want), "{want} in {got:#?}");
        }
        // Control: a job that is right has no problem at all.
        assert!(
            messages(&with_jobs(
                json!([{ "name": "ok", "process": "web", "command": ["x"] }])
            ))
            .is_empty()
        );
    }

    #[test]
    fn a_workload_holds_at_most_fifty_jobs() {
        let jobs: Vec<Value> = (0..51)
            .map(|i| json!({ "name": format!("j{i}"), "process": "web", "command": ["x"] }))
            .collect();
        let got = messages(&with_jobs(Value::Array(jobs.clone())));
        assert!(
            got.contains(&"/jobs at most 50 jobs per workload".to_owned()),
            "{got:#?}"
        );
        assert!(messages(&with_jobs(Value::Array(jobs[..50].to_vec()))).is_empty());
    }

    #[test]
    fn the_backoff_doubles_up_to_its_cap() {
        let b = JobBackoff::default();
        assert_eq!(
            (0..8).map(|n| b.wait_s(n)).collect::<Vec<_>>(),
            [10, 20, 40, 80, 160, 320, 600, 600]
        );
        assert_eq!(b.wait_s(40), 600, "no overflow");
    }

    #[test]
    fn a_new_job_is_every_default() {
        let job = Job::new("report", "web", vec!["bin/report".into()]);
        assert_eq!(
            serde_json::to_value(&job).unwrap(),
            json!({ "name": "report", "process": "web", "command": ["bin/report"] })
        );
    }
}

#[cfg(test)]
mod l4_tests {
    #![allow(
        clippy::unwrap_used,
        reason = "a test: a failed assertion is the failure"
    )]

    use serde_json::{Value, json};

    use super::Workload;

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

    /// A database and a broker with public ports (TCP and UDP), an internal one, and `routes`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the callers write the JSON inline"
    )]
    fn with_routes(routes: Value) -> Workload {
        serde_json::from_value(json!({
            "processes": [{
                "name": "db",
                "image": { "registry": "ghcr.io", "repository": "acme/db", "digest": DIGEST },
                "ports": [
                    { "name": "pg", "port": 5432, "expose": "public" },
                    { "name": "admin", "port": 9187 },
                    { "name": "stats", "port": 8125, "protocol": "udp", "expose": "public" },
                ],
            }, {
                "name": "mq",
                "image": { "registry": "ghcr.io", "repository": "acme/mq", "digest": DIGEST },
                "ports": [{ "name": "amqp", "port": 5671, "expose": "public" }],
            }],
            "routes": [{ "name": "web", "process": "mq", "port": "amqp" }],
            "l4_routes": routes,
        }))
        .unwrap()
    }

    fn pointers(w: &Workload) -> Vec<(String, String)> {
        w.problems()
            .into_iter()
            .map(|p| (p.pointer, p.message))
            .collect()
    }

    /// Spec H06 decision 16: TLS routes share an asked node port by SNI name; a
    /// UDP route, an allow-list and a health check as written pass.
    #[test]
    fn layer4_routes_as_decision_16_writes_them_pass() {
        let w = with_routes(json!([
            { "name": "sql", "process": "db", "port": "pg", "node_port": 15432, "tls": "passthrough",
              "hosts": ["db.example.com"], "ip_allow": ["203.0.113.0/24", "2001:db8::/32"] },
            { "name": "broker", "process": "mq", "port": "amqp", "node_port": 15432, "tls": "terminate",
              "hosts": ["mq.example.com"], "proxy_protocol": "v1",
              "health": { "http_path": "/healthz", "interval_s": 30 } },
            { "name": "stats", "process": "db", "port": "stats" },
        ]));
        assert!(pointers(&w).is_empty(), "{:?}", pointers(&w));
        let broker = &w.l4_routes[1];
        let health = broker.health.as_ref().unwrap();
        assert_eq!(
            (
                health.interval_s,
                health.timeout_s,
                health.healthy,
                health.unhealthy
            ),
            (30, 5, 2, 3)
        );
        // Written back as read: the defaults stay out.
        let stats = serde_json::to_value(&w.l4_routes[2]).unwrap();
        assert_eq!(
            stats,
            json!({ "name": "stats", "process": "db", "port": "stats" })
        );
    }

    /// Each rule names its pointer.
    #[test]
    fn layer4_routes_are_checked() {
        let w = with_routes(json!([
            { "name": "web", "process": "db", "port": "pg" },
            { "name": "x", "process": "nope", "port": "pg" },
            { "name": "y", "process": "db", "port": "admin" },
            { "name": "z", "process": "db", "port": "pg", "node_port": 443 },
            { "name": "u", "process": "db", "port": "stats", "tls": "terminate", "proxy_protocol": "v2" },
            { "name": "h", "process": "db", "port": "pg", "hosts": ["db.example.com"] },
            { "name": "i", "process": "db", "port": "pg", "tls": "passthrough",
              "hosts": ["Bad Host", "db.example.com", "db.example.com"], "ip_allow": ["10.0.0.0/33"],
              "health": { "interval_s": 0, "unhealthy": 101, "http_path": "healthz" } },
        ]));
        let found = pointers(&w);
        let at = |pointer: &str| found.iter().filter(|(p, _)| p == pointer).count();
        assert_eq!(
            at("/l4_routes/0/name"),
            1,
            "an HTTP route's name: {found:?}"
        );
        assert_eq!(at("/l4_routes/1/process"), 1);
        assert_eq!(at("/l4_routes/2/port"), 1, "an internal port");
        assert_eq!(at("/l4_routes/3/node_port"), 1);
        assert_eq!(at("/l4_routes/4/tls"), 1, "TLS on UDP");
        assert_eq!(at("/l4_routes/4/proxy_protocol"), 1);
        assert_eq!(at("/l4_routes/5/hosts"), 1, "SNI names without TLS");
        assert_eq!(at("/l4_routes/6/hosts/0"), 1);
        assert_eq!(at("/l4_routes/6/hosts/2"), 1, "listed twice");
        assert_eq!(at("/l4_routes/6/ip_allow/0"), 1);
        assert_eq!(at("/l4_routes/6/health/interval_s"), 1);
        assert_eq!(at("/l4_routes/6/health/unhealthy"), 1);
        assert_eq!(at("/l4_routes/6/health/http_path"), 1);
        assert_eq!(found.len(), 13, "{found:?}");
    }

    /// Spec 089 / H68 decision 12: a helper only its app reaches takes no route of either kind, even
    /// at a public port; the same routes to the process without `reach` pass.
    #[test]
    fn no_route_goes_to_a_helper_only_its_app_reaches() {
        let mut w = with_routes(json!([{ "name": "broker", "process": "mq", "port": "amqp" }]));
        assert!(pointers(&w).is_empty(), "{:?}", pointers(&w));
        let mut helper = serde_json::to_value(&w.processes[1]).unwrap();
        helper["reach"] = json!("app");
        w.processes[1] = serde_json::from_value(helper).unwrap();
        let found = pointers(&w);
        let at: Vec<&str> = found.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            at,
            ["/routes/0/process", "/l4_routes/0/process"],
            "{found:?}"
        );
    }

    /// One node port asked twice: only TLS routes share it, each with SNI names of its own; the
    /// other transport's port of the same number is another port.
    #[test]
    fn a_node_port_is_shared_only_by_tls_routes() {
        let plain = with_routes(json!([
            { "name": "a", "process": "db", "port": "pg", "node_port": 15000 },
            { "name": "b", "process": "mq", "port": "amqp", "node_port": 15000, "tls": "passthrough" },
            { "name": "c", "process": "db", "port": "stats", "node_port": 15000 },
        ]));
        let found = pointers(&plain);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "/l4_routes/1/node_port");
        assert!(
            found[0].1.contains("only TLS routes share a port"),
            "{found:?}"
        );

        let same_name = with_routes(json!([
            { "name": "a", "process": "db", "port": "pg", "node_port": 15000, "tls": "passthrough",
              "hosts": ["db.example.com"] },
            { "name": "b", "process": "mq", "port": "amqp", "node_port": 15000, "tls": "terminate",
              "hosts": ["db.example.com"] },
        ]));
        let found = pointers(&same_name);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "/l4_routes/1/hosts");
    }

    /// A workload without layer-4 routes writes no `l4_routes`, so its hash is what it was.
    #[test]
    fn a_workload_without_layer4_routes_keeps_its_hash() {
        let w = with_routes(json!([]));
        assert!(!w.canonical_json().contains("l4_routes"));
        let schema = Workload::json_schema();
        assert!(
            schema["$defs"].get("L4Route").is_some(),
            "{}",
            schema["$defs"]
        );
    }
}
